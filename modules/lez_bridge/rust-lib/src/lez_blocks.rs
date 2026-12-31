// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per-deployment cache of LEZ blocks that mention a bridge's config PDA.
//!
//! Public chain data only. Holds `next_block` (every block from the deployment's
//! `genesis_lez_block` through `next_block - 1` has been read) and, for each read block whose
//! serialized bytes contain the 32-byte bridge config PDA, its block number and bytes.
//!
//! Used by private redemption planning (`names_plan_redeem`) to skip exit commitments `E` already
//! seen on chain (even on a restored wallet with empty local `exit_next`) and by `names_redeem`
//! to fail closed before proposing if `E` already appears in any cached block.
//!
//! Known limit: whole-block byte matching also counts a reverted transaction carrying `E`, so a
//! reverted burn of `E` also refuses (erring on the safe side).

use crate::config::Deployment;
use crate::lez::{self, LezRpc, Problem};
use crate::util::{self, hex_bytes, to_hex};
use crate::wallet;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Maximum time one foreground module call spends syncing LEZ blocks before saving progress and
/// answering `reading`.
pub const DEFAULT_BUDGET_MS: u64 = 8_000;
/// Minimum interval between consecutive `getBlockRange` STARTS (500 ms => at most 2 calls/second,
/// leaving ample headroom under the public endpoint's 50 req / 10 s IP limit).
pub const MIN_RANGE_INTERVAL_MS: u64 = 500;
/// Maximum concurrent `getBlockRange` calls in flight from the background worker.
pub const MAX_IN_FLIGHT: usize = 3;
/// Cache lag (in unread blocks) above which syncing runs in the background worker instead of the
/// foreground. Within this threshold `lez_blocks_status` answers `"done"` and `plan_redeem`/
/// `redeem` top up in the foreground.
pub const BACKGROUND_THRESHOLD: u64 = 500;
/// Maximum frequency at which the background worker flushes the cache file to disk while running.
pub const SAVE_INTERVAL_MS: u64 = 10_000;
/// Fallback pause (seconds) after an HTTP 429 (`rate_limited`) with no `Retry-After` header.
pub const DEFAULT_RETRY_AFTER_S: u64 = 10;
/// Backoff delays (ms) before the 1st, 2nd, and 3rd retries of a range after a transient failure
/// (timeout, connection error, or HTTP 502/503/504). A 4th transient failure of the same range
/// ends the read with a fatal error.
pub const TRANSIENT_BACKOFF_MS: [u64; 3] = [2_000, 5_000, 10_000];
/// Duration (ms) after a transient failure during which the scheduler keeps at most 1 range in
/// flight before returning to the pacer's ceiling ([`MAX_IN_FLIGHT`]).
pub const TRANSIENT_SINGLE_FLIGHT_MS: u64 = 60_000;
/// Reply latency threshold (ms) below which a `getBlockRange` reply counts as fast for ramping
/// concurrency up (3 in a row) or doubling range size back up (5 in a row).
pub const FAST_REPLY_THRESHOLD_MS: u64 = 3_000;
/// Consecutive fast (< 3 s) replies needed to step allowed in-flight ranges up by 1 (1 -> 2 -> 3).
pub const FAST_REPLIES_FOR_IN_FLIGHT_STEP: u32 = 3;
/// Smallest `getBlockRange` size after halving on transient failures (100 -> 50 -> 25).
pub const MIN_RANGE_SIZE: u64 = 25;
/// Consecutive fast (< 3 s) replies needed to double the current range size back up (25 -> 50 -> 100).
pub const FAST_REPLIES_FOR_RANGE_DOUBLE: u32 = 5;
/// Number of blocks past a failed `reply_too_large` range before lifting the halved size ceiling.
pub const TOO_LARGE_CEILING_BLOCKS: u64 = 1_000;
/// Number of recent cached head blocks re-read in the first range whenever the tip moves past the
/// cache, so unfinalized head replacements on chains without finality are picked up automatically.
pub const HEAD_REREAD_BLOCKS: u64 = 12;
/// Consecutive transient `getLastBlockId` failures in `status()` before returning `"error"`.
pub const TIP_TRANSIENT_ERROR_THRESHOLD: u32 = 4;
/// Plain note shown while `status()` or foreground handover waits after a slow transient reply.
pub const SLOW_ENDPOINT_NOTE: &str = "The Logos endpoint is slow; asking again";
/// Plain note shown when a confirmed LEZ chain restart resets the block cache back to genesis.
pub const CHAIN_RESTARTED_NOTE: &str =
    "The Logos chain was restarted: the app is reading it again from the start.";
/// Minimum interval (ms) between chain-reset probes for one deployment, and minimum wait before
/// a second agreeing read can confirm a suspected chain reset (30 s).
pub const RESET_PROBE_INTERVAL_MS: u64 = 30_000;

/// In-memory pacing state (and test budget override) for LEZ block syncing.
#[derive(Default)]
pub struct SyncState {
    pub last_range_ms: Option<u64>,
    #[cfg(test)]
    pub budget_override_ms: Option<u64>,
}

/// Why a block scan is currently waiting rather than actively dispatching new requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScanWaiting {
    /// Paused after an HTTP 429 (`rate_limited`); `seconds` is the remaining wait, rounded up.
    RateLimited { seconds: u64 },
    /// Waiting to retry a range after a transient failure (timeout, connection error, 502/503/504);
    /// `seconds` is the remaining wait, rounded up.
    Retrying { seconds: u64 },
    /// `getLastBlockId` (or a foreground top-up handover) hit a transient failure; the screen
    /// polls again on its own.
    SlowEndpoint,
    /// Paused because another bridge deployment is using the module's single background reader.
    OtherBridge,
}

impl ScanWaiting {
    pub fn note(&self) -> Option<String> {
        match self {
            ScanWaiting::Retrying { seconds } => {
                Some(format!("The Logos endpoint is slow; trying again in {seconds} s"))
            }
            ScanWaiting::SlowEndpoint => Some(SLOW_ENDPOINT_NOTE.to_owned()),
            _ => None,
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            ScanWaiting::RateLimited { seconds } => json!({
                "reason": "rate_limited",
                "seconds": seconds,
            }),
            ScanWaiting::Retrying { seconds } => json!({
                "reason": "retrying",
                "seconds": seconds,
                "note": format!("The Logos endpoint is slow; trying again in {seconds} s"),
            }),
            ScanWaiting::SlowEndpoint => json!({
                "reason": "retrying",
                "note": SLOW_ENDPOINT_NOTE,
            }),
            ScanWaiting::OtherBridge => json!({
                "reason": "other_bridge",
            }),
        }
    }
}

/// Status reply of `lez_blocks_status()`.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockCacheStatus {
    /// `"reading"`, `"done"`, or `"error"`.
    pub state: &'static str,
    pub progress: BlockScanProgress,
    pub error: Option<String>,
}

impl BlockCacheStatus {
    pub fn note(&self) -> Option<String> {
        if self.state == "reading" {
            self.progress.note()
        } else {
            None
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "progress": self.progress.to_json(),
            "note": self.note(),
            "error": self.error,
        })
    }
}

/// Event delivered to the active background worker loop.
enum WorkerEvent {
    Response(u64, u64, Result<Value, Problem>),
    Wake,
}

/// Result of a non-blocking pacer acquisition by the background worker.
enum AcquireResult {
    Acquired(PacerPermit),
    Wait(Duration),
    AtCapacity,
}

/// Result of a budget-bounded blocking pacer acquisition by the foreground top-up.
enum BlockAcquire {
    Acquired(PacerPermit),
    BudgetExceeded,
}

/// Result of a pacing acquisition by a send-back block scan (`lez::scan_blocks`).
pub(crate) enum ScanAcquire {
    Acquired { permit: PacerPermit, rl_waited_ms: u64 },
    RateLimited { retry_after: u64 },
    BudgetExceeded,
}

/// Module-wide `getBlockRange` pacer shared by the single background reader, foreground
/// `plan_redeem`/`redeem` top-ups, AND send-back block scans (`lez::scan_blocks`):
/// - never more than [`MAX_IN_FLIGHT`] (3) `getBlockRange` calls in flight across the module;
/// - call STARTS at least [`MIN_RANGE_INTERVAL_MS`] (500 ms) apart across the module;
/// - any HTTP 429 (`rate_limited`) pauses EVERY new start across the module for `Retry-After`
///   clamped to `1..=60` s (or [`DEFAULT_RETRY_AFTER_S`] = 10 s when absent).
pub(crate) struct BlockPacer {
    state: Mutex<PacerState>,
    cv: Condvar,
}

#[derive(Default)]
struct PacerState {
    in_flight: usize,
    last_start: Option<Instant>,
    paused_until: Option<Instant>,
    wake_tx: Option<mpsc::Sender<WorkerEvent>>,
    #[cfg(test)]
    stand_in_last_start_ms: Option<u64>,
    #[cfg(test)]
    stand_in_paused_until_ms: u64,
}

pub(crate) struct PacerPermit {
    pacer: Arc<BlockPacer>,
    released: bool,
}

pub(crate) fn clamp_retry_after(retry_after: Option<u64>) -> u64 {
    retry_after
        .map(|s| s.clamp(lez::MIN_RETRY_AFTER_S, lez::MAX_RETRY_AFTER_S))
        .unwrap_or(DEFAULT_RETRY_AFTER_S)
}

impl PacerPermit {
    /// Records an HTTP 429 (`rate_limited`) pause and releases this in-flight slot atomically under
    /// the pacer lock so no waiter can sneak a new start in before the 429 pause takes effect.
    pub(crate) fn note_rate_limited(mut self, retry_after: Option<u64>) {
        let wait_s = clamp_retry_after(retry_after);
        let now = Instant::now();
        let until = now
            .checked_add(Duration::from_secs(wait_s))
            .or_else(|| now.checked_add(Duration::from_secs(DEFAULT_RETRY_AFTER_S)));
        let wake = {
            let mut guard = self.pacer.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(until) = until {
                guard.paused_until = Some(guard.paused_until.map_or(until, |p| p.max(until)));
            }
            if !self.released {
                guard.in_flight = guard.in_flight.saturating_sub(1);
                self.released = true;
            }
            self.pacer.cv.notify_all();
            guard.wake_tx.clone()
        };
        if let Some(tx) = wake {
            let _ = tx.send(WorkerEvent::Wake);
        }
    }

    #[cfg(test)]
    fn note_rate_limited_stand_in(mut self, retry_after: Option<u64>, now_ms: u64) {
        let wait_s = clamp_retry_after(retry_after);
        let wait_ms = wait_s.saturating_mul(1_000);
        let now = Instant::now();
        let until = now
            .checked_add(Duration::from_secs(wait_s))
            .or_else(|| now.checked_add(Duration::from_secs(DEFAULT_RETRY_AFTER_S)));
        let wake = {
            let mut guard = self.pacer.state.lock().unwrap_or_else(|e| e.into_inner());
            let until_ms = now_ms.saturating_add(wait_ms);
            guard.stand_in_paused_until_ms = guard.stand_in_paused_until_ms.max(until_ms);
            if let Some(until) = until {
                guard.paused_until = Some(guard.paused_until.map_or(until, |p| p.max(until)));
            }
            if !self.released {
                guard.in_flight = guard.in_flight.saturating_sub(1);
                self.released = true;
            }
            self.pacer.cv.notify_all();
            guard.wake_tx.clone()
        };
        if let Some(tx) = wake {
            let _ = tx.send(WorkerEvent::Wake);
        }
    }
}

impl Drop for PacerPermit {
    fn drop(&mut self) {
        if !self.released {
            let wake = {
                let mut guard = self.pacer.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.in_flight = guard.in_flight.saturating_sub(1);
                self.released = true;
                self.pacer.cv.notify_all();
                guard.wake_tx.clone()
            };
            if let Some(tx) = wake {
                let _ = tx.send(WorkerEvent::Wake);
            }
        }
    }
}

impl BlockPacer {
    fn new() -> Arc<Self> {
        Arc::new(BlockPacer {
            state: Mutex::new(PacerState::default()),
            cv: Condvar::new(),
        })
    }

    fn set_wake_tx(&self, wake_tx: Option<mpsc::Sender<WorkerEvent>>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.wake_tx = wake_tx;
    }

    #[cfg(test)]
    pub(crate) fn has_active_worker(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wake_tx
            .is_some()
    }

    /// Remaining seconds (rounded up, >= 1) if a 429 pause is active right now.
    fn rate_limit_seconds_left(&self) -> Option<u64> {
        let now = Instant::now();
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let until = guard.paused_until?;
        if until <= now {
            return None;
        }
        let rem = until.saturating_duration_since(now);
        let secs = rem.as_nanos().div_ceil(1_000_000_000) as u64;
        Some(secs.max(1))
    }

    fn earliest_start(guard: &PacerState) -> Option<Instant> {
        let by_interval = guard
            .last_start
            .map(|prev| prev + Duration::from_millis(MIN_RANGE_INTERVAL_MS));
        match (by_interval, guard.paused_until) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Non-blocking acquire used by the background worker loop.
    fn try_acquire(self: &Arc<Self>) -> AcquireResult {
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.in_flight >= MAX_IN_FLIGHT {
            return AcquireResult::AtCapacity;
        }
        if let Some(earliest) = Self::earliest_start(&guard) {
            if now < earliest {
                return AcquireResult::Wait(earliest.saturating_duration_since(now));
            }
        }
        guard.in_flight += 1;
        guard.last_start = Some(now);
        AcquireResult::Acquired(PacerPermit {
            pacer: self.clone(),
            released: false,
        })
    }

    /// Blocking acquire used by foreground `plan_redeem`/`redeem` top-ups, bounded by `budget_ms`.
    fn acquire_blocking(
        self: &Arc<Self>,
        started: Instant,
        budget_ms: u64,
        has_made_call: bool,
    ) -> BlockAcquire {
        let deadline = started + Duration::from_millis(budget_ms);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            let earliest = Self::earliest_start(&guard);
            let rate_limited = guard.paused_until.is_some_and(|u| u > now);

            if guard.in_flight < MAX_IN_FLIGHT && earliest.is_none_or(|e| now >= e) {
                guard.in_flight += 1;
                guard.last_start = Some(now);
                return BlockAcquire::Acquired(PacerPermit {
                    pacer: self.clone(),
                    released: false,
                });
            }

            if guard.in_flight >= MAX_IN_FLIGHT {
                if now >= deadline {
                    return BlockAcquire::BudgetExceeded;
                }
                let wait = deadline.saturating_duration_since(now);
                let (g, _) = self
                    .cv
                    .wait_timeout(guard, wait.max(Duration::from_millis(1)))
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                continue;
            }

            let target = earliest.unwrap();
            let need = target.saturating_duration_since(now);
            if (has_made_call || rate_limited) && target >= deadline {
                return BlockAcquire::BudgetExceeded;
            }
            let (g, _) = self
                .cv
                .wait_timeout(guard, need)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    /// Blocking acquire used by send-back block scans (`lez::scan_blocks`).
    /// Enforces the module-wide `MAX_IN_FLIGHT` (3), `MIN_RANGE_INTERVAL_MS` (500 ms), and shared
    /// HTTP 429 `paused_until`. All waits (429 pause, capacity, and spacing) are bounded by
    /// `max_budget_wait_ms` (what is left of `SCAN_BUDGET_MS`), and 429 pauses are additionally
    /// bounded by `max_rl_wait_ms`.
    pub(crate) fn acquire_for_scan(
        self: &Arc<Self>,
        max_rl_wait_ms: u64,
        max_budget_wait_ms: u64,
    ) -> ScanAcquire {
        let mut rl_waited_ms = 0u64;
        let deadline = Instant::now() + Duration::from_millis(max_budget_wait_ms);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = Instant::now();
            let earliest = Self::earliest_start(&guard);

            if guard.in_flight < MAX_IN_FLIGHT && earliest.is_none_or(|e| now >= e) {
                guard.in_flight += 1;
                guard.last_start = Some(now);
                return ScanAcquire::Acquired {
                    permit: PacerPermit {
                        pacer: self.clone(),
                        released: false,
                    },
                    rl_waited_ms,
                };
            }

            let budget_rem = deadline.saturating_duration_since(now);
            if budget_rem.is_zero() {
                if let Some(until) = guard.paused_until {
                    if until > now {
                        let secs = until
                            .saturating_duration_since(now)
                            .as_nanos()
                            .div_ceil(1_000_000_000) as u64;
                        return ScanAcquire::RateLimited {
                            retry_after: secs.max(1),
                        };
                    }
                }
                return ScanAcquire::BudgetExceeded;
            }

            if let Some(until) = guard.paused_until {
                if until > now {
                    let rem = until.saturating_duration_since(now);
                    let rem_ms = rem.as_millis().min(u128::from(u64::MAX)) as u64;
                    let budget_rem_ms = budget_rem.as_millis().min(u128::from(u64::MAX)) as u64;
                    if rl_waited_ms.saturating_add(rem_ms) > max_rl_wait_ms || rem_ms > budget_rem_ms {
                        let secs = rem.as_nanos().div_ceil(1_000_000_000) as u64;
                        return ScanAcquire::RateLimited {
                            retry_after: secs.max(1),
                        };
                    }
                    let wait_start = Instant::now();
                    let (g, _) = self
                        .cv
                        .wait_timeout(guard, rem.min(budget_rem))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = g;
                    let slept = wait_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                    rl_waited_ms = rl_waited_ms.saturating_add(slept.min(rem_ms));
                    continue;
                }
            }

            if guard.in_flight >= MAX_IN_FLIGHT {
                let (g, _) = self
                    .cv
                    .wait_timeout(guard, budget_rem)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                continue;
            }

            let target = earliest.unwrap();
            let need = target.saturating_duration_since(now);
            if need > budget_rem {
                return ScanAcquire::BudgetExceeded;
            }
            let (g, _) = self
                .cv
                .wait_timeout(guard, need)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
    }

    /// Stand-in clock acquire used only by single-threaded unit tests that drive `wallet::clock`.
    #[cfg(test)]
    fn acquire_stand_in(
        self: &Arc<Self>,
        started_ms: u64,
        budget_ms: u64,
        has_made_call: bool,
        legacy_last_range_ms: Option<u64>,
    ) -> BlockAcquire {
        loop {
            let now = wallet::clock::now_ms();
            let (need_wait, rate_limited) = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let last = match (guard.stand_in_last_start_ms, legacy_last_range_ms) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let by_interval = last.map_or(0, |prev| prev.saturating_add(MIN_RANGE_INTERVAL_MS));
                let earliest = by_interval.max(guard.stand_in_paused_until_ms);
                let rl = guard.stand_in_paused_until_ms > now;
                if guard.in_flight < MAX_IN_FLIGHT && now >= earliest {
                    guard.in_flight += 1;
                    guard.stand_in_last_start_ms = Some(now);
                    return BlockAcquire::Acquired(PacerPermit {
                        pacer: self.clone(),
                        released: false,
                    });
                }
                (earliest.saturating_sub(now), rl)
            };
            if (has_made_call || rate_limited)
                && now.saturating_sub(started_ms).saturating_add(need_wait) >= budget_ms
            {
                return BlockAcquire::BudgetExceeded;
            }
            if need_wait > 0 {
                wallet::clock::sleep_ms(need_wait);
            } else {
                std::thread::yield_now();
            }
        }
    }
}

/// One queued request for the module's single background block reader.
struct WorkerRequest {
    slot: Arc<DeploymentSlot>,
    path: PathBuf,
    deployment: String,
    config_pda: [u8; 32],
    genesis: u64,
    target_block: u64,
    finalized: Option<u64>,
    raw_rpc: Arc<dyn LezRpc + Send + Sync>,
    reset_note: Option<String>,
}

#[derive(Default)]
struct ReaderControl {
    /// Cache path of the deployment currently being scanned by the single background reader.
    active: Option<PathBuf>,
    active_slot: Option<Arc<DeploymentSlot>>,
    /// Next deployment waiting to take over the single background reader once `active` stops.
    pending: Option<WorkerRequest>,
    /// Wake channel for the active worker loop.
    wake_tx: Option<mpsc::Sender<WorkerEvent>>,
    /// Whether the single background reader thread is currently running.
    thread_running: bool,
}

/// Module-wide scheduler: at most ONE background LEZ block reader across all deployments,
/// sharing one [`BlockPacer`] with foreground `plan_redeem`/`redeem` top-ups.
///
/// Lock order is strictly: `slot.cache` -> `control` -> `slot.status` -> `pacer.state`.
/// Never hold two `DeploymentSlot::status` locks simultaneously.
struct BlockReader {
    slots: Mutex<HashMap<PathBuf, Arc<DeploymentSlot>>>,
    control: Mutex<ReaderControl>,
    pacer: Arc<BlockPacer>,
}

impl BlockReader {
    fn new() -> Arc<Self> {
        Arc::new(BlockReader {
            slots: Mutex::new(HashMap::new()),
            control: Mutex::new(ReaderControl::default()),
            pacer: BlockPacer::new(),
        })
    }

    fn get_slot(&self, path: &Path) -> Arc<DeploymentSlot> {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                Arc::new(DeploymentSlot {
                    status: Mutex::new(WorkerSnapshot::default()),
                    cache: Mutex::new(SharedCache::default()),
                })
            })
            .clone()
    }

    fn is_yield_requested(&self, path: &Path) -> bool {
        let ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.pending.as_ref().is_some_and(|p| p.path != path)
    }

    /// Schedules `req` on the module's single background reader.
    ///
    /// If another deployment's worker is currently running, signals it to yield at its next safe
    /// point (no new starts, drain in-flight calls, apply in order, save cache) and queues `req`
    /// to run immediately after.
    fn enqueue_worker(self: &Arc<Self>, req: WorkerRequest, next_block: u64) {
        let (wake_tx, should_spawn) = {
            let mut ctrl = self.control.lock().unwrap_or_else(|e| e.into_inner());

            // Already actively scanning this deployment with no handover pending.
            // Re-check `slot.status.running` under the same `control` lock so a request arriving
            // between a run's final status update and `ctrl.active` being cleared is never dropped.
            if ctrl.active.as_ref() == Some(&req.path) && ctrl.pending.is_none() {
                let still_running = req
                    .slot
                    .status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .running;
                if still_running {
                    return;
                }
            }
            // Already queued as the pending deployment.
            if ctrl.pending.as_ref().is_some_and(|p| p.path == req.path) {
                return;
            }

            // If a different deployment is actively running, mark it yielding.
            if ctrl.active.as_ref().is_some_and(|p| p != &req.path) {
                if let Some(active_slot) = &ctrl.active_slot {
                    let mut snap = active_slot.status.lock().unwrap_or_else(|e| e.into_inner());
                    snap.yielding = true;
                }
            }

            // If a different deployment was queued in `pending`, mark it paused for other bridge.
            if let Some(prev) = ctrl.pending.take() {
                if prev.path != req.path {
                    let mut snap = prev.slot.status.lock().unwrap_or_else(|e| e.into_inner());
                    snap.running = false;
                    snap.yielding = false;
                    snap.paused_for_other = true;
                    snap.paused_for_other_reported = false;
                }
            }

            // Mark the requested deployment as running from `next_block` with fresh counters.
            {
                let mut snap = req.slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.initialized = true;
                snap.genesis_block = req.genesis;
                snap.next_block = next_block;
                snap.target_block = req.target_block;
                snap.running = true;
                snap.yielding = false;
                snap.paused_for_other = false;
                snap.paused_for_other_reported = false;
                snap.calls = 0;
                snap.retried = 0;
                snap.retry_until = None;
                snap.reset_note = req.reset_note.clone();
                snap.error = None;
                snap.error_reported = false;
            }

            ctrl.pending = Some(req);
            let wake_tx = ctrl.wake_tx.clone();
            let should_spawn = if !ctrl.thread_running {
                ctrl.thread_running = true;
                true
            } else {
                false
            };
            (wake_tx, should_spawn)
        };

        if let Some(tx) = wake_tx {
            let _ = tx.send(WorkerEvent::Wake);
        }
        if should_spawn {
            let reader = self.clone();
            std::thread::spawn(move || run_reader_loop(reader));
        }
    }
}

#[cfg(not(test))]
fn reader_for(_data_dir: &Path) -> Arc<BlockReader> {
    static MODULE_READER: OnceLock<Arc<BlockReader>> = OnceLock::new();
    MODULE_READER.get_or_init(BlockReader::new).clone()
}

/// In tests, each test creates its own temporary `data_dir`, so keying by `data_dir` gives all
/// deployments within a test the exact same single `BlockReader` + `BlockPacer` while keeping
/// unrelated parallel `cargo test` cases isolated from one another.
#[cfg(test)]
fn reader_for(data_dir: &Path) -> Arc<BlockReader> {
    static TEST_READERS: OnceLock<Mutex<HashMap<PathBuf, Arc<BlockReader>>>> = OnceLock::new();
    let map = TEST_READERS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(data_dir.to_path_buf())
        .or_insert_with(BlockReader::new)
        .clone()
}

/// Shared module-wide `getBlockRange` pacer for `data_dir` (one process-wide pacer outside tests;
/// one per `data_dir` inside tests so parallel unit tests stay isolated while callers sharing a
/// `data_dir` share the exact same pacer).
pub(crate) fn pacer_for(data_dir: &Path) -> Arc<BlockPacer> {
    reader_for(data_dir).pacer.clone()
}

struct DeploymentSlot {
    /// Brief-lock snapshot read by `lez_blocks_status()` and foreground lag checks without ever
    /// waiting on `cache`. Lock order is ALWAYS `cache` -> `control` -> `status`.
    status: Mutex<WorkerSnapshot>,
    /// Single writer lock for this deployment's in-memory cache and on-disk file.
    cache: Mutex<SharedCache>,
}

#[derive(Clone, Debug, Default)]
struct WorkerSnapshot {
    initialized: bool,
    running: bool,
    yielding: bool,
    paused_for_other: bool,
    paused_for_other_reported: bool,
    genesis_block: u64,
    next_block: u64,
    target_block: u64,
    calls: u64,
    retried: u64,
    retry_until: Option<Instant>,
    tip_transient_failures: u32,
    reset_note: Option<String>,
    error: Option<String>,
    error_reported: bool,
}

impl WorkerSnapshot {
    fn retry_seconds_left(&self) -> Option<u64> {
        let now = Instant::now();
        let until = self.retry_until?;
        if until <= now {
            return None;
        }
        let rem = until.saturating_duration_since(now);
        let secs = rem.as_nanos().div_ceil(1_000_000_000) as u64;
        Some(secs.max(1))
    }
}

#[derive(Default)]
struct SharedCache {
    cache: Option<BlockCache>,
    last_range_ms: Option<u64>,
    /// True once the cached chain has been verified against the live LEZ chain at least once in
    /// this process (either by re-reading a cached block or by scanning fresh blocks from genesis).
    verified_this_process: bool,
    /// Timestamp (ms, via `retry::clock::now_ms`) of the last chain-reset probe for this
    /// deployment, pacing lagging-tip and follow-up probes to at most once per 30 s.
    last_probe_ms: Option<u64>,
    /// In-memory suspected chain reset awaiting a second agreeing read >= 30 s later.
    suspected_reset: Option<SuspectedReset>,
    /// Tracks `(finalized_height, first_seen_ms)` when `getLastFinalizedBlockId` reports a
    /// non-zero height below `genesis_block`, so a stuck finality cursor falls back to the
    /// two-read rule instead of blocking reset checks forever.
    stuck_finalized: Option<(u64, u64)>,
    /// Most recent finalized block height reported by `getLastFinalizedBlockId`, if the chain
    /// reports finality; used so head re-reads never re-read at or below a finalized block.
    last_finalized: Option<u64>,
}

#[cfg(test)]
pub(crate) fn reset_process_check_for_test(data_dir: &Path, path: &Path) {
    let reader = reader_for(data_dir);
    let slot = reader.get_slot(path);
    let mut shared = slot.cache.lock().unwrap_or_else(|e| e.into_inner());
    shared.cache = None;
    shared.verified_this_process = false;
    shared.last_probe_ms = None;
    shared.stuck_finalized = None;
    shared.last_finalized = None;
    shared.suspected_reset = None;
    let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
    *snap = WorkerSnapshot::default();
}

#[cfg(test)]
fn suspected_reset_for_test(data_dir: &Path, path: &Path) -> Option<SuspectedReset> {
    let reader = reader_for(data_dir);
    let slot = reader.get_slot(path);
    let shared = slot.cache.lock().unwrap_or_else(|e| e.into_inner());
    shared.suspected_reset.clone()
}

/// Unread blocks in `next_block..=tip`.
pub fn behind_blocks(next_block: u64, tip: u64) -> u64 {
    tip.saturating_add(1).saturating_sub(next_block)
}

/// First block to ask for when reading up to `tip`: when `next_block` is past `genesis` and
/// `next_block <= tip`, steps back up to [`HEAD_REREAD_BLOCKS`] blocks (clamped to `genesis`, and
/// strictly above `finalized` when the chain reports a finalized height) so replaced unfinalized
/// head blocks are refreshed in the same first request with no extra call.
pub fn head_reread_start(
    genesis: u64,
    next_block: u64,
    tip: u64,
    finalized: Option<u64>,
) -> u64 {
    if next_block <= genesis || next_block > tip {
        return next_block;
    }
    let mut start = next_block.saturating_sub(HEAD_REREAD_BLOCKS).max(genesis);
    if let Some(fin) = finalized {
        start = start.max(fin.saturating_add(1));
    }
    start.min(next_block)
}

/// One cached LEZ block whose raw bytes contain the bridge's 32-byte config PDA.
#[derive(Clone, Debug, PartialEq)]
pub struct CachedBlock {
    pub block: u64,
    pub bytes: Vec<u8>,
}

/// Per-deployment cache of bridge-touching LEZ blocks.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockCache {
    pub deployment: String,
    pub config_pda: [u8; 32],
    pub genesis_block: u64,
    /// SHA-256 of the raw bytes of `genesis_block` when read, used to distinguish a lagging RPC
    /// from a restarted chain when no bridge-touching block exists at or below the reported tip.
    pub genesis_hash: Option<[u8; 32]>,
    /// Every block in `genesis_block .. next_block` has been read.
    pub next_block: u64,
    pub blocks: Vec<CachedBlock>,
}

/// Progress reported when syncing hits its per-call time budget or while the background worker runs.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockScanProgress {
    pub scanned: u64,
    pub total: u64,
    pub next_block: u64,
    pub target_block: u64,
    pub waiting: Option<ScanWaiting>,
    pub calls: u64,
    pub retried: u64,
    pub custom_note: Option<String>,
}

impl BlockScanProgress {
    pub fn new(genesis_block: u64, next_block: u64, tip: u64) -> Self {
        let total = tip.saturating_sub(genesis_block).saturating_add(1);
        let scanned = next_block.saturating_sub(genesis_block).min(total);
        BlockScanProgress {
            scanned,
            total,
            next_block,
            target_block: tip,
            waiting: None,
            calls: 0,
            retried: 0,
            custom_note: None,
        }
    }

    pub fn with_stats(mut self, waiting: Option<ScanWaiting>, calls: u64, retried: u64) -> Self {
        self.waiting = waiting;
        self.calls = calls;
        self.retried = retried;
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.custom_note = Some(note.into());
        self
    }

    pub fn message(&self) -> String {
        format!(
            "Reading the bridge's Logos blocks: {} of {} blocks",
            util::format_amount(u128::from(self.scanned), 0),
            util::format_amount(u128::from(self.total), 0),
        )
    }

    pub fn note(&self) -> Option<String> {
        self.waiting
            .as_ref()
            .and_then(ScanWaiting::note)
            .or_else(|| self.custom_note.clone())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "scanned": self.scanned,
            "total": self.total,
            "next_block": self.next_block,
            "last_block": self.next_block.saturating_sub(1),
            "target_block": self.target_block,
            "message": self.message(),
            "waiting": self.waiting.as_ref().map(ScanWaiting::to_json),
            "note": self.note(),
            "calls": self.calls,
            "retried": self.retried,
        })
    }
}

/// Result of syncing the deployment's LEZ block cache within a per-call time budget.
#[derive(Clone, Debug)]
pub enum SyncOutcome {
    Done(BlockCache),
    Reading(BlockScanProgress),
}

/// First LEZ block to scan for a deployment (`bridge.genesis_lez_block`, or 1 when absent).
pub fn genesis_block(d: &Deployment) -> u64 {
    d.bridge["genesis_lez_block"].as_u64().unwrap_or(1)
}

/// Public-data cache file path for one deployment in the module's data folder.
pub fn cache_path(data_dir: &Path, deployment: &str, config_pda: &[u8; 32]) -> PathBuf {
    let safe_name: String = deployment
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    data_dir.join("lez-blocks").join(format!("{safe_name}-{}.json", &to_hex(config_pda)[..16]))
}

impl BlockCache {
    pub fn empty(deployment: &str, config_pda: [u8; 32], genesis_block: u64) -> Self {
        BlockCache {
            deployment: deployment.to_owned(),
            config_pda,
            genesis_block,
            genesis_hash: None,
            next_block: genesis_block,
            blocks: Vec::new(),
        }
    }

    pub fn load(path: &Path, deployment: &str, config_pda: [u8; 32], genesis_block: u64) -> Self {
        Self::try_load(path, deployment, config_pda, genesis_block)
            .unwrap_or_else(|| Self::empty(deployment, config_pda, genesis_block))
    }

    fn try_load(path: &Path, deployment: &str, config_pda: [u8; 32], genesis_block: u64) -> Option<Self> {
        let v = util::read_json(path)?;
        if v["version"].as_u64()? != 1 {
            return None;
        }
        if v["deployment"].as_str()? != deployment {
            return None;
        }
        if v["config_pda"].as_str()? != lez::b58(&config_pda) {
            return None;
        }
        if v["genesis_block"].as_u64()? != genesis_block {
            return None;
        }
        let genesis_hash = match v.get("genesis_hash") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(util::hex32(s).ok()?),
            Some(_) => return None,
        };
        let next_block = v["next_block"].as_u64()?;
        if next_block < genesis_block {
            return None;
        }
        let mut blocks = Vec::new();
        for item in v["blocks"].as_array()? {
            let block = item["block"].as_u64()?;
            if block < genesis_block || block >= next_block {
                return None;
            }
            let bytes = hex_bytes(item["bytes"].as_str()?).ok()?;
            blocks.push(CachedBlock { block, bytes });
        }
        blocks.sort_by_key(|b| b.block);
        blocks.dedup_by_key(|b| b.block);
        Some(BlockCache {
            deployment: deployment.to_owned(),
            config_pda,
            genesis_block,
            genesis_hash,
            next_block,
            blocks,
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let entries: Vec<Value> = self
            .blocks
            .iter()
            .filter(|b| b.block >= self.genesis_block && b.block < self.next_block)
            .map(|b| json!({ "block": b.block, "bytes": to_hex(&b.bytes) }))
            .collect();
        let mut doc = json!({
            "version": 1,
            "deployment": self.deployment,
            "config_pda": lez::b58(&self.config_pda),
            "genesis_block": self.genesis_block,
            "next_block": self.next_block,
            "blocks": entries,
        });
        if let Some(h) = self.genesis_hash {
            doc["genesis_hash"] = Value::from(to_hex(&h));
        }
        util::write_private(path, doc.to_string().as_bytes()).map_err(|e| format!("cannot save the Logos block cache: {e}"))
    }

    fn record_block(&mut self, block: u64, bytes: Vec<u8>) {
        if let Some(last) = self.blocks.last_mut() {
            if last.block == block {
                last.bytes = bytes;
                return;
            }
            if last.block < block {
                self.blocks.push(CachedBlock { block, bytes });
                return;
            }
        }
        match self.blocks.binary_search_by_key(&block, |b| b.block) {
            Ok(idx) => self.blocks[idx].bytes = bytes,
            Err(idx) => self.blocks.insert(idx, CachedBlock { block, bytes }),
        }
    }

    /// Replaces cached bridge blocks in `a..=end` with `bridge_blocks` after a reply for `a..=end`
    /// has been read, and advances `next_block` without ever moving it backwards.
    pub fn replace_range(&mut self, a: u64, end: u64, bridge_blocks: Vec<CachedBlock>) {
        if a <= end {
            self.blocks.retain(|b| b.block < a || b.block > end);
        }
        for blk in bridge_blocks {
            self.record_block(blk.block, blk.bytes);
        }
        match end.checked_add(1) {
            Some(next) => self.next_block = self.next_block.max(next),
            None => self.next_block = u64::MAX,
        }
    }

    /// Returns the latest block number if exit commitment `e` (32 bytes) appears in ANY cached block.
    pub fn find_commitment(&self, e: &[u8; 32]) -> Option<u64> {
        self.blocks
            .iter()
            .rev()
            .find(|b| b.bytes.windows(32).any(|w| w == e))
            .map(|b| b.block)
    }

    /// Matches many 32-byte exit commitments against every cached block in one pass, returning
    /// the latest block number in which each matched commitment appears.
    pub fn find_commitments(&self, targets: &[[u8; 32]]) -> HashMap<[u8; 32], u64> {
        let mut found = HashMap::new();
        if targets.is_empty() || self.blocks.is_empty() {
            return found;
        }
        let mut remaining: std::collections::HashSet<[u8; 32]> = targets.iter().copied().collect();
        // 65,536-bit (8 KB) 2-byte prefix filter so non-matching 32-byte windows reject in O(1).
        let mut prefix = [0u64; 1024];
        for t in &remaining {
            let p = u16::from_le_bytes([t[0], t[1]]) as usize;
            prefix[p >> 6] |= 1u64 << (p & 63);
        }
        for blk in self.blocks.iter().rev() {
            if blk.bytes.len() < 32 {
                continue;
            }
            for w in blk.bytes.windows(32) {
                let p = u16::from_le_bytes([w[0], w[1]]) as usize;
                if (prefix[p >> 6] & (1u64 << (p & 63))) == 0 {
                    continue;
                }
                let key: [u8; 32] = w.try_into().unwrap();
                if remaining.remove(&key) {
                    found.insert(key, blk.block);
                    if remaining.is_empty() {
                        return found;
                    }
                }
            }
        }
        found
    }
}

/// Parsed result of one `getBlockRange(a, b)` call before applying it to [`BlockCache`].
#[derive(Clone, Debug, PartialEq)]
pub enum RangeOutcome {
    /// Every block in `a..=end` was readable; `bridge_blocks` holds those mentioning `config_pda`.
    Full { end: u64, bridge_blocks: Vec<CachedBlock> },
    /// A short reply or unreadable block after reading `read_count` blocks (`a .. a + read_count`).
    PartialErr { read_count: u64, bridge_blocks: Vec<CachedBlock>, error: String },
    /// A fatal non-429 RPC error or invalid response with zero readable blocks.
    FatalErr { error: String },
}

/// Maximum number of completed out-of-order ranges buffered ahead of `cache.next_block` before
/// pausing new lookahead dispatches (retries of earlier ranges are still dispatched).
pub const MAX_COMPLETED_LOOKAHEAD: usize = 16;

/// Parses one `getBlockRange(a, b)` JSON result, keeping any readable prefix blocks containing
/// `config_pda` and reporting any short reply, oversized (>4 MB) block, or unreadable block as a
/// fatal range error.
pub fn parse_range_response(a: u64, b: u64, val: &Value, config_pda: &[u8; 32]) -> RangeOutcome {
    let Some(span) = b.checked_sub(a).and_then(|d| d.checked_add(1)) else {
        return RangeOutcome::FatalErr {
            error: format!("invalid getBlockRange({a}, {b})"),
        };
    };
    let Ok(want) = usize::try_from(span) else {
        return RangeOutcome::FatalErr {
            error: format!("invalid getBlockRange({a}, {b})"),
        };
    };
    let Some(list) = val.as_array() else {
        return RangeOutcome::FatalErr { error: "getBlockRange gave no list".to_owned() };
    };
    if list.is_empty() {
        return RangeOutcome::FatalErr { error: format!("getBlockRange({a}, {b}) returned 0 of {want} blocks") };
    }
    let mut bridge_blocks = Vec::new();
    for (k, blk) in list.iter().take(want).enumerate() {
        if blk.is_null() {
            return RangeOutcome::PartialErr {
                read_count: k as u64,
                bridge_blocks,
                error: format!("block {} from getBlockRange is missing (null)", a + k as u64),
            };
        }
        let Some(raw) = lez::state_bytes(blk) else {
            return RangeOutcome::PartialErr {
                read_count: k as u64,
                bridge_blocks,
                error: format!("block {} from getBlockRange isn't readable bytes", a + k as u64),
            };
        };
        let blk_num = a + k as u64;
        if raw.len() > crate::util::MAX_SINGLE_BLOCK_BYTES {
            let mb = crate::util::MAX_SINGLE_BLOCK_BYTES / (1024 * 1024);
            return RangeOutcome::PartialErr {
                read_count: k as u64,
                bridge_blocks,
                error: format!("block {blk_num} from getBlockRange is larger than {mb} MB"),
            };
        }
        if raw.windows(32).any(|w| w == config_pda) {
            bridge_blocks.push(CachedBlock { block: blk_num, bytes: raw });
        }
    }
    if list.len() < want {
        return RangeOutcome::PartialErr {
            read_count: list.len() as u64,
            bridge_blocks,
            error: format!("getBlockRange({a}, {b}) returned {} of {want} blocks", list.len()),
        };
    }
    RangeOutcome::Full { end: b, bridge_blocks }
}

/// Next step for the background worker driver (pure, deterministic; testable with a stand-in clock).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerAction {
    /// Start a `getBlockRange(a, b)` call now.
    Dispatch(u64, u64),
    /// Wait up to `ms` for either an in-flight call to return or the next start/pause deadline.
    Wait(u64),
    /// Wait for an in-flight call to return (no dispatch timer pending).
    WaitResult,
    /// Persist the dirty cache now (>= `SAVE_INTERVAL_MS` since last save).
    Save,
    /// Finished reading every block up to `target_block`.
    Done,
    /// Stopped on a fatal error (the unbroken run is already applied to the cache).
    Failed(String),
}

/// Next step for the paced background worker loop (which delegates timing and concurrency to
/// [`BlockPacer`]).
#[derive(Clone, Debug, PartialEq, Eq)]
enum WorkStep {
    ReadyToDispatch,
    Wait(u64),
    WaitResult,
    Save,
    Done,
    Yielded,
    Failed(String),
}

/// Pure scheduler for the background LEZ block reader:
/// - starts with 1 `getBlockRange` call in flight, stepping up to 2 then [`MAX_IN_FLIGHT`] (3)
///   only after [`FAST_REPLIES_FOR_IN_FLIGHT_STEP`] (3) consecutive replies under 3 s; any
///   transient failure drops it back to 1 for 60 s;
/// - call STARTS at least [`MIN_RANGE_INTERVAL_MS`] (500 ms) apart;
/// - applies results strictly in block order (unbroken run from `cache.next_block`);
/// - HTTP 429 (`rate_limited`) pauses every new start for `Retry-After` (or [`DEFAULT_RETRY_AFTER_S`])
///   and re-queues the range;
/// - transient failures (timeouts, connection errors, HTTP 502/503/504) halve the current range
///   size (100 -> 50 -> 25), re-queue the failed range split into pieces of the new size with
///   2 s / 5 s / 10 s backoff, and cap in-flight calls to 1 for 60 s; 5 consecutive fast (< 3 s)
///   replies double the range size back up to 100; only a 4th transient failure at the same first
///   block at the smallest size ends the read;
/// - yielding for another deployment dispatches no new ranges, waits for all in-flight calls to
///   return, applies the contiguous prefix in order, and stops cleanly;
/// - any other error, short reply, or unreadable block stops dispatching new ranges, finishes any
///   earlier in-flight ranges, preserves the unbroken run, and reports the error;
/// - requests periodic saves at most every [`SAVE_INTERVAL_MS`] (10 s).
pub struct WorkerScheduler {
    pub target_block: u64,
    pub config_pda: [u8; 32],
    apply_next: u64,
    next_dispatch: Option<u64>,
    done: bool,
    retry_queue: BTreeMap<(u64, u64), u64>,
    panicked_once: BTreeSet<(u64, u64)>,
    transient_failures: HashMap<u64, u32>,
    in_flight: BTreeMap<u64, (u64, u64)>,
    completed: BTreeMap<u64, RangeOutcome>,
    last_start_ms: Option<u64>,
    paused_until_ms: u64,
    allowed_in_flight: usize,
    fast_in_flight_streak: u32,
    range_size: u64,
    fast_range_streak: u32,
    too_large_ceiling: Option<(u64, u64)>,
    single_flight_until_ms: Option<u64>,
    last_save_ms: u64,
    calls: u64,
    retried: u64,
    dirty: bool,
    stopping: bool,
    yielding: bool,
    terminal_error: Option<String>,
}

impl WorkerScheduler {
    pub fn new(start_block: u64, target_block: u64, config_pda: [u8; 32], now_ms: u64) -> Self {
        WorkerScheduler {
            target_block,
            config_pda,
            apply_next: start_block,
            next_dispatch: (start_block <= target_block).then_some(start_block),
            done: start_block > target_block,
            retry_queue: BTreeMap::new(),
            panicked_once: BTreeSet::new(),
            transient_failures: HashMap::new(),
            in_flight: BTreeMap::new(),
            completed: BTreeMap::new(),
            last_start_ms: None,
            paused_until_ms: 0,
            allowed_in_flight: 1,
            fast_in_flight_streak: 0,
            range_size: lez::MAX_RANGE,
            fast_range_streak: 0,
            too_large_ceiling: None,
            single_flight_until_ms: None,
            last_save_ms: now_ms,
            calls: 0,
            retried: 0,
            dirty: false,
            stopping: false,
            yielding: false,
            terminal_error: None,
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn last_save_ms(&self) -> u64 {
        self.last_save_ms
    }

    pub fn calls(&self) -> u64 {
        self.calls
    }

    pub fn retried(&self) -> u64 {
        self.retried
    }

    pub fn request_yield(&mut self) {
        self.yielding = true;
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn completed_len(&self) -> usize {
        self.completed.len()
    }

    pub fn range_size(&self) -> u64 {
        self.range_size
    }

    fn max_range_size(&self) -> u64 {
        match self.too_large_ceiling {
            Some((largest_failed, _)) => (largest_failed / 2).max(1).min(lez::MAX_RANGE),
            None => lez::MAX_RANGE,
        }
    }

    /// Maximum concurrent ranges allowed at `now_ms`: starts at 1, steps to 2 then
    /// [`MAX_IN_FLIGHT`] (3) after 3 consecutive fast (< 3 s) replies, and drops back to 1 for
    /// 60 s after any transient failure.
    pub fn max_in_flight(&self, now_ms: u64) -> usize {
        if self.single_flight_until_ms.is_some_and(|until| now_ms < until) {
            1
        } else {
            self.allowed_in_flight.min(MAX_IN_FLIGHT)
        }
    }

    /// Remaining backoff wait (ms) for the next queued transient retry at `now_ms`, if any.
    pub fn retry_wait_ms(&self, now_ms: u64) -> Option<u64> {
        if self.stopping || self.yielding || self.terminal_error.is_some() {
            return None;
        }
        let &ready_at = self.retry_queue.values().next()?;
        if ready_at > now_ms {
            Some(ready_at - now_ms)
        } else {
            None
        }
    }

    /// Current waiting reason for `lez_blocks_status()` at `now_ms`.
    pub fn waiting_at(&self, now_ms: u64) -> Option<ScanWaiting> {
        if self.yielding {
            return Some(ScanWaiting::OtherBridge);
        }
        if self.stopping || self.terminal_error.is_some() {
            return None;
        }
        if self.paused_until_ms > now_ms {
            let secs = (self.paused_until_ms - now_ms).div_ceil(1_000).max(1);
            return Some(ScanWaiting::RateLimited { seconds: secs });
        }
        if let Some(rem_ms) = self.retry_wait_ms(now_ms) {
            let secs = rem_ms.div_ceil(1_000).max(1);
            return Some(ScanWaiting::Retrying { seconds: secs });
        }
        None
    }

    /// Snapshot of `BlockCacheStatus` derived from the scheduler and cache at `now_ms`.
    pub fn status_at(&self, cache: &BlockCache, now_ms: u64) -> BlockCacheStatus {
        if let Some(err) = &self.terminal_error {
            BlockCacheStatus {
                state: "error",
                progress: BlockScanProgress::new(cache.genesis_block, cache.next_block, self.target_block)
                    .with_stats(None, self.calls, self.retried),
                error: Some(err.clone()),
            }
        } else if self.done || self.apply_next > self.target_block {
            BlockCacheStatus {
                state: "done",
                progress: BlockScanProgress::new(cache.genesis_block, cache.next_block, self.target_block)
                    .with_stats(None, self.calls, self.retried),
                error: None,
            }
        } else {
            BlockCacheStatus {
                state: "reading",
                progress: BlockScanProgress::new(cache.genesis_block, cache.next_block, self.target_block)
                    .with_stats(self.waiting_at(now_ms), self.calls, self.retried),
                error: None,
            }
        }
    }

    pub fn mark_saved(&mut self, now_ms: u64) {
        self.dirty = false;
        self.last_save_ms = now_ms;
    }

    fn earliest_start_ms(&self) -> u64 {
        let by_interval = match self.last_start_ms {
            Some(prev) => prev.saturating_add(MIN_RANGE_INTERVAL_MS),
            None => 0,
        };
        by_interval.max(self.paused_until_ms)
    }

    fn next_ready_ms(&self) -> u64 {
        let retry_ready = self.retry_queue.values().next().copied().unwrap_or(0);
        self.earliest_start_ms().max(retry_ready)
    }

    fn first_error(&self) -> Option<(u64, &str)> {
        self.completed.iter().find_map(|(&start, outcome)| match outcome {
            RangeOutcome::FatalErr { error } | RangeOutcome::PartialErr { error, .. } => Some((start, error.as_str())),
            RangeOutcome::Full { .. } => None,
        })
    }

    fn take_dispatch(&mut self, now_ms: u64) -> (u64, u64) {
        let (a, b) = if let Some(((ra, rb), ready_at)) = self.retry_queue.pop_first() {
            if rb.saturating_sub(ra).saturating_add(1) > self.range_size {
                let end = rb.min(ra.saturating_add(self.range_size - 1));
                if let Some(next_start) = end.checked_add(1) {
                    if next_start <= rb {
                        self.retry_queue.insert((next_start, rb), ready_at);
                    }
                }
                (ra, end)
            } else {
                (ra, rb)
            }
        } else {
            let a = self.next_dispatch.expect("take_dispatch called with no work");
            let b = self.target_block.min(a.saturating_add(self.range_size - 1));
            self.next_dispatch = b.checked_add(1).filter(|&n| n <= self.target_block);
            (a, b)
        };
        self.in_flight.insert(a, (b, now_ms));
        self.last_start_ms = Some(now_ms);
        self.calls += 1;
        (a, b)
    }

    /// Computes the next action at `now_ms`. Calling this when a dispatch is ready records the
    /// range in `in_flight` and sets `last_start_ms = Some(now_ms)`.
    pub fn next_action(&mut self, _cache: &BlockCache, now_ms: u64) -> WorkerAction {
        if let Some(err) = &self.terminal_error {
            return WorkerAction::Failed(err.clone());
        }
        if self.stopping {
            if let Some((err_start, err_msg)) = self.first_error() {
                if self.in_flight.keys().any(|&s| s < err_start) {
                    return WorkerAction::WaitResult;
                }
                let msg = err_msg.to_owned();
                self.terminal_error = Some(msg.clone());
                return WorkerAction::Failed(msg);
            }
            return WorkerAction::Failed("Logos block scan stopped unexpectedly".to_owned());
        }
        if self.done || self.apply_next > self.target_block {
            return WorkerAction::Done;
        }
        if self.dirty && now_ms.saturating_sub(self.last_save_ms) >= SAVE_INTERVAL_MS {
            return WorkerAction::Save;
        }
        let has_work = !self.retry_queue.is_empty()
            || (self.next_dispatch.is_some() && self.completed.len() < MAX_COMPLETED_LOOKAHEAD);
        if has_work && self.in_flight.len() < self.max_in_flight(now_ms) {
            let earliest = self.next_ready_ms();
            if now_ms < earliest {
                return WorkerAction::Wait(earliest - now_ms);
            }
            let (a, b) = self.take_dispatch(now_ms);
            return WorkerAction::Dispatch(a, b);
        }
        WorkerAction::WaitResult
    }

    /// Computes the next step for the live background reader loop (whose dispatch timing and
    /// concurrency ceiling are enforced globally by [`BlockPacer`]).
    fn next_work_step(&mut self, _cache: &BlockCache, now_ms: u64) -> WorkStep {
        if self.yielding {
            if !self.in_flight.is_empty() {
                return WorkStep::WaitResult;
            }
            return WorkStep::Yielded;
        }
        if let Some(err) = &self.terminal_error {
            return WorkStep::Failed(err.clone());
        }
        if self.stopping {
            if let Some((err_start, err_msg)) = self.first_error() {
                if self.in_flight.keys().any(|&s| s < err_start) {
                    return WorkStep::WaitResult;
                }
                let msg = err_msg.to_owned();
                self.terminal_error = Some(msg.clone());
                return WorkStep::Failed(msg);
            }
            return WorkStep::Failed("Logos block scan stopped unexpectedly".to_owned());
        }
        if self.done || self.apply_next > self.target_block {
            return WorkStep::Done;
        }
        if self.dirty && now_ms.saturating_sub(self.last_save_ms) >= SAVE_INTERVAL_MS {
            return WorkStep::Save;
        }
        let has_work = !self.retry_queue.is_empty()
            || (self.next_dispatch.is_some() && self.completed.len() < MAX_COMPLETED_LOOKAHEAD);
        if has_work && self.in_flight.len() < self.max_in_flight(now_ms) {
            if let Some(wait_ms) = self.retry_wait_ms(now_ms) {
                return WorkStep::Wait(wait_ms);
            }
            return WorkStep::ReadyToDispatch;
        }
        if self.in_flight.is_empty() {
            let msg = "background Logos block reader had no work in flight".to_owned();
            self.terminal_error = Some(msg.clone());
            return WorkStep::Failed(msg);
        }
        WorkStep::WaitResult
    }

    /// Feeds one completed `getBlockRange(a, b)` reply into the scheduler at `now_ms`, applying
    /// any newly contiguous prefix starting at `cache.next_block`.
    pub fn on_response(
        &mut self,
        a: u64,
        b: u64,
        res: Result<Value, Problem>,
        cache: &mut BlockCache,
        now_ms: u64,
    ) {
        let started_ms = self.in_flight.remove(&a).map(|(_, s)| s);
        match res {
            Err(p) if p.code == "rate_limited" => {
                self.fast_in_flight_streak = 0;
                self.fast_range_streak = 0;
                if !self.stopping && !self.yielding {
                    self.retried += 1;
                    let wait_s = clamp_retry_after(p.retry_after);
                    let wait_ms = wait_s.saturating_mul(1_000);
                    self.paused_until_ms = self.paused_until_ms.max(now_ms.saturating_add(wait_ms));
                    self.retry_queue.entry((a, b)).or_insert(0);
                }
                return;
            }
            Err(p) if p.code == "helper_panic" => {
                self.fast_in_flight_streak = 0;
                self.fast_range_streak = 0;
                if !self.stopping && !self.yielding && self.panicked_once.insert((a, b)) {
                    self.retried += 1;
                    self.retry_queue.entry((a, b)).or_insert(0);
                    return;
                }
                self.completed.insert(a, RangeOutcome::FatalErr { error: p.message });
                self.stopping = true;
            }
            Err(p) if p.code == "reply_too_large" => {
                if self.stopping || self.yielding {
                    return;
                }
                let span = b.saturating_sub(a).saturating_add(1);
                if span <= 1 {
                    self.completed.insert(
                        a,
                        RangeOutcome::FatalErr {
                            error: format!("Logos block {a} is too large to read"),
                        },
                    );
                    self.stopping = true;
                } else {
                    let half = (span / 2).max(1);
                    let mid = a + half - 1;
                    self.range_size = self.range_size.min(half).max(1);
                    self.fast_range_streak = 0;
                    self.retried += 1;
                    self.too_large_ceiling = Some(match self.too_large_ceiling {
                        Some((prev_span, prev_end)) => (prev_span.max(span), prev_end.max(b)),
                        None => (span, b),
                    });
                    self.retry_queue.insert((a, mid), 0);
                    self.retry_queue.insert((mid + 1, b), 0);
                    return;
                }
            }
            Err(p) if crate::retry::is_lez_retryable_outage(&p) => {
                if self.stopping || self.yielding {
                    return;
                }
                self.allowed_in_flight = 1;
                self.fast_in_flight_streak = 0;
                self.fast_range_streak = 0;
                let count = self.transient_failures.entry(a).or_insert(0);
                *count += 1;
                let failures = *count;
                let at_smallest_size = b.saturating_sub(a).saturating_add(1) <= MIN_RANGE_SIZE;
                if failures >= (TRANSIENT_BACKOFF_MS.len() as u32 + 1) && at_smallest_size {
                    self.completed.insert(a, RangeOutcome::FatalErr { error: p.message });
                    self.stopping = true;
                } else {
                    let idx = (failures as usize)
                        .saturating_sub(1)
                        .min(TRANSIENT_BACKOFF_MS.len() - 1);
                    let backoff_ms = TRANSIENT_BACKOFF_MS[idx];
                    self.retried += 1;
                    let single_until = now_ms.saturating_add(TRANSIENT_SINGLE_FLIGHT_MS);
                    self.single_flight_until_ms = Some(
                        self.single_flight_until_ms
                            .map_or(single_until, |prev| prev.max(single_until)),
                    );
                    self.range_size = self.range_size.min((self.range_size / 2).max(MIN_RANGE_SIZE));
                    let ready_at = now_ms.saturating_add(backoff_ms);
                    let mut piece_start = a;
                    while piece_start <= b {
                        let piece_end = b.min(piece_start.saturating_add(self.range_size - 1));
                        self.retry_queue.insert((piece_start, piece_end), ready_at);
                        if piece_end == b {
                            break;
                        }
                        match piece_end.checked_add(1) {
                            Some(next) => piece_start = next,
                            None => break,
                        }
                    }
                    return;
                }
            }
            Err(p) => {
                self.completed.insert(a, RangeOutcome::FatalErr { error: p.message });
                self.stopping = true;
            }
            Ok(val) => {
                let outcome = parse_range_response(a, b, &val, &self.config_pda);
                if a == cache.genesis_block {
                    let read_genesis = matches!(
                        outcome,
                        RangeOutcome::Full { .. } | RangeOutcome::PartialErr { read_count: 1.., .. }
                    );
                    if read_genesis {
                        if let Some(raw) = val
                            .as_array()
                            .and_then(|l| l.first())
                            .filter(|v| !v.is_null())
                            .and_then(lez::state_bytes)
                        {
                            cache.genesis_hash = Some(util::sha256(&[&raw]));
                        }
                    }
                }
                if matches!(outcome, RangeOutcome::PartialErr { .. } | RangeOutcome::FatalErr { .. }) {
                    self.stopping = true;
                } else {
                    self.transient_failures.remove(&a);
                    let reply_ms = started_ms.map_or(FAST_REPLY_THRESHOLD_MS, |s| now_ms.saturating_sub(s));
                    if reply_ms < FAST_REPLY_THRESHOLD_MS {
                        if self.single_flight_until_ms.is_none_or(|until| now_ms >= until) {
                            if self.allowed_in_flight < MAX_IN_FLIGHT {
                                self.fast_in_flight_streak += 1;
                                if self.fast_in_flight_streak >= FAST_REPLIES_FOR_IN_FLIGHT_STEP {
                                    self.allowed_in_flight = (self.allowed_in_flight + 1).min(MAX_IN_FLIGHT);
                                    self.fast_in_flight_streak = 0;
                                }
                            }
                        } else {
                            self.fast_in_flight_streak = 0;
                        }
                        let max_range = self.max_range_size();
                        if self.range_size < max_range {
                            self.fast_range_streak += 1;
                            if self.fast_range_streak >= FAST_REPLIES_FOR_RANGE_DOUBLE {
                                self.range_size = (self.range_size * 2).min(max_range);
                                self.fast_range_streak = 0;
                            }
                        }
                    } else {
                        self.fast_in_flight_streak = 0;
                        self.fast_range_streak = 0;
                    }
                }
                self.completed.insert(a, outcome);
            }
        }
        self.drain_completed(cache);
    }

    fn drain_completed(&mut self, cache: &mut BlockCache) {
        while let Some(outcome) = self.completed.remove(&self.apply_next) {
            let a = self.apply_next;
            match outcome {
                RangeOutcome::Full { end, bridge_blocks } => {
                    cache.replace_range(a, end, bridge_blocks);
                    self.dirty = true;
                    match end.checked_add(1) {
                        Some(next) => self.apply_next = next,
                        None => {
                            self.apply_next = u64::MAX;
                            self.done = true;
                            break;
                        }
                    }
                    if let Some((_, failed_end)) = self.too_large_ceiling {
                        if self.apply_next > failed_end.saturating_add(TOO_LARGE_CEILING_BLOCKS) {
                            self.too_large_ceiling = None;
                        }
                    }
                    if end >= self.target_block {
                        self.done = true;
                        break;
                    }
                }
                RangeOutcome::PartialErr { read_count, bridge_blocks, error } => {
                    if read_count > 0 {
                        let end = a.saturating_add(read_count - 1);
                        cache.replace_range(a, end, bridge_blocks);
                        self.apply_next = a.checked_add(read_count).unwrap_or(u64::MAX);
                        self.dirty = true;
                    }
                    self.terminal_error = Some(error);
                    self.stopping = true;
                    break;
                }
                RangeOutcome::FatalErr { error } => {
                    self.terminal_error = Some(error);
                    self.stopping = true;
                    break;
                }
            }
        }
    }
}

fn ensure_cache<'a>(
    shared: &'a mut SharedCache,
    path: &Path,
    deployment: &str,
    config_pda: [u8; 32],
    genesis: u64,
    tip: Option<u64>,
) -> &'a mut BlockCache {
    let reload = shared.cache.as_ref().is_none_or(|c| {
        c.deployment != deployment || c.config_pda != config_pda || c.genesis_block != genesis
    });
    if reload {
        shared.cache = Some(BlockCache::load(path, deployment, config_pda, genesis));
        shared.verified_this_process = false;
        shared.last_probe_ms = None;
        shared.last_finalized = None;
        shared.suspected_reset = None;
    }
    let cache = shared.cache.as_mut().unwrap();
    // Never blindly wipe on a lagging tip alone; callers distinguish a lagging RPC from a real
    // chain restart by reading a cached block (or genesis) via `probe_chain_reset`.
    let _ = tip;
    cache
}

/// What a single `getBlockRange([h, h])` reset probe saw when it did not match the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
enum ResetEvidence {
    EmptyRange,
    Refused(String),
    NullBlock,
    DifferentBytes,
}

/// In-memory suspected chain reset remembered after a single bad probe answer, awaiting a second
/// agreeing read at least [`RESET_PROBE_INTERVAL_MS`] (30 s) later after a fresh `getLastBlockId`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SuspectedReset {
    #[cfg_attr(not(test), allow(dead_code))]
    probe_block: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    seen: ResetEvidence,
    at_ms: u64,
}

/// Outcome of one raw `getBlockRange([h, h])` probe against the live LEZ chain.
enum ResetProbe {
    SameChain,
    /// Chain reported a last finalized block below `cache.genesis_block` while `tip >= genesis_block`,
    /// so no cached block (not even `genesis_block`) is finalized yet and none may be used as reset
    /// evidence.
    NoFinalizedCandidate(u64),
    Suspected {
        probe_block: u64,
        seen: ResetEvidence,
        finalized_limit: Option<u64>,
    },
    Outage(Problem),
}

/// Decision from checking whether the live LEZ chain matches our cached blocks, enforcing the
/// two-read confirmation rule and 30 s per-deployment probe pacing.
enum ResetCheckDecision {
    /// Chain matches the cache (or no probe was needed) and tip is not lagging.
    Proceed { finalized_checked: bool },
    /// Keep the cache and report `"reading"` (lagging tip, suspected reset awaiting second read,
    /// paced probe within 30 s, or outage during probe).
    WaitReading(ScanWaiting),
    /// Second agreeing reset probe (>= 30 s after the first, after a fresh `getLastBlockId`)
    /// confirmed a chain restart.
    ConfirmedReset,
}

enum ExpectedBlock<'a> {
    Exact(&'a [u8]),
    Genesis(Option<[u8; 32]>),
}

/// Result of asking the LEZ RPC for its last finalized block height (`getLastFinalizedBlockId`).
enum FinalizedQuery {
    /// Chain reported a valid finalized block height (`< lez::MAX_BLOCK_HEIGHT`).
    Height(u64),
    /// Chain/endpoint does not report a finalized block (method refused / HTTP 4xx / `null`).
    NotReported,
    /// Endpoint hit an outage, rate limit, or unreadable/out-of-range reply.
    Outage(Problem),
}

fn is_transient_refusal_message(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    const TRANSIENT_WORDS: &[&str] = &[
        "rate limit",
        "too many",
        "busy",
        "timeout",
        "timed out",
        "unavailable",
        "overloaded",
        "internal error",
        "try again",
    ];
    TRANSIENT_WORDS.iter().any(|w| m.contains(w))
}

/// Per-endpoint memory of RPC endpoints that refused `getLastFinalizedBlockId` with HTTP 403/4xx
/// or JSON-RPC method-not-found, so the bridge stops wasting a call per probe against proxies that
/// do not expose that method.
static FINALIZED_UNSUPPORTED: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn finalized_unsupported() -> &'static Mutex<std::collections::HashSet<String>> {
    FINALIZED_UNSUPPORTED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

fn query_finalized_block(rpc: &dyn LezRpc) -> FinalizedQuery {
    let endpoint = rpc.describe();
    if finalized_unsupported()
        .lock()
        .ok()
        .is_some_and(|s| s.contains(&endpoint))
    {
        return FinalizedQuery::NotReported;
    }
    match rpc.call("getLastFinalizedBlockId", json!([])) {
        Ok(Value::Null) => FinalizedQuery::NotReported,
        Ok(v) => match v.as_u64() {
            // A 0 finalized height means the endpoint does not track finality: fall back to the
            // two-read rule instead of stalling reset checks forever.
            Some(0) => FinalizedQuery::NotReported,
            Some(h) if h < lez::MAX_BLOCK_HEIGHT => FinalizedQuery::Height(h),
            Some(h) => FinalizedQuery::Outage(Problem::new(
                "out_of_range",
                format!("getLastFinalizedBlockId gave an out-of-range block height ({h})"),
            )),
            None => FinalizedQuery::Outage(Problem::new(
                "unreachable",
                "getLastFinalizedBlockId gave an unreadable block height".to_owned(),
            )),
        },
        Err(p) => {
            if p.code == "rate_limited" || crate::retry::is_lez_outage(&p) {
                return FinalizedQuery::Outage(p);
            }
            if p.code == "refused" {
                if is_transient_refusal_message(&p.message) {
                    return FinalizedQuery::Outage(p);
                }
                if let Ok(mut s) = finalized_unsupported().lock() {
                    s.insert(endpoint);
                }
                return FinalizedQuery::NotReported;
            }
            if p.http_status.is_some_and(|c| (400..500).contains(&c) && c != 429) {
                if let Ok(mut s) = finalized_unsupported().lock() {
                    s.insert(endpoint);
                }
                return FinalizedQuery::NotReported;
            }
            FinalizedQuery::Outage(p)
        }
    }
}

/// Reads one block from the chain (`getBlockRange([h, h])`) and compares it with the cache:
/// - Queries `getLastFinalizedBlockId` when supported by the chain; when the chain reports a
///   finalized block height `fin`, restricts the probe ceiling to `tip.min(fin)` so an unfinalized
///   block that could still change is never used as reset evidence.
/// - Picks the newest cached bridge block `<= probe_ceiling`, or the deployment's `genesis_block`
///   if none exists at or below `probe_ceiling` and either `genesis_block <= probe_ceiling` or
///   `tip < genesis_block`. If `tip >= genesis_block` and the chain's reported finalized block is
///   still below `genesis_block`, returns `NoFinalizedCandidate` without probing unfinalized blocks.
/// - Same bytes => `SameChain` (lagging RPC or intact chain; clears any suspicion and keeps cache).
/// - Different bytes, empty list, `[null]` entry, non-transient `refused`, or `Null` above tip =>
///   `Suspected` (never wipes on a single read alone; callers confirm only after a second agreeing
///   probe >= [`RESET_PROBE_INTERVAL_MS`] later after a fresh `getLastBlockId`).
/// - Any RPC outage, rate limit, or unreadable/garbage reply => `Outage` (never a reset).
fn probe_chain_reset(rpc: &dyn LezRpc, cache: &BlockCache, tip: u64) -> ResetProbe {
    probe_chain_reset_inner(rpc, cache, tip, false).0
}

fn probe_chain_reset_inner(
    rpc: &dyn LezRpc,
    cache: &BlockCache,
    tip: u64,
    ignore_finalized: bool,
) -> (ResetProbe, Option<u64>) {
    let finalized_limit = if ignore_finalized {
        None
    } else {
        match query_finalized_block(rpc) {
            FinalizedQuery::Height(h) => Some(h),
            FinalizedQuery::NotReported => None,
            FinalizedQuery::Outage(p) => return (ResetProbe::Outage(p), None),
        }
    };
    let probe_ceiling = match finalized_limit {
        Some(fin) => tip.min(fin),
        None => tip,
    };

    let candidate = cache.blocks.iter().rev().find(|b| b.block <= probe_ceiling);
    let (probe_block, expected) = match candidate {
        Some(cb) => (cb.block, ExpectedBlock::Exact(&cb.bytes)),
        None => {
            if cache.genesis_block <= probe_ceiling || tip < cache.genesis_block {
                (cache.genesis_block, ExpectedBlock::Genesis(cache.genesis_hash))
            } else {
                return (
                    ResetProbe::NoFinalizedCandidate(finalized_limit.unwrap_or(0)),
                    finalized_limit,
                );
            }
        }
    };

    let probe = match rpc.call("getBlockRange", json!([probe_block, probe_block])) {
        Err(p) => {
            if p.code == "rate_limited" || crate::retry::is_lez_outage(&p) {
                return (ResetProbe::Outage(p), finalized_limit);
            }
            if p.code == "refused" {
                if is_transient_refusal_message(&p.message) {
                    return (ResetProbe::Outage(p), finalized_limit);
                }
                return (
                    ResetProbe::Suspected {
                        probe_block,
                        seen: ResetEvidence::Refused(p.message),
                        finalized_limit,
                    },
                    finalized_limit,
                );
            }
            ResetProbe::Outage(p)
        }
        Ok(Value::Array(list)) => {
            if list.is_empty() {
                return (
                    ResetProbe::Suspected {
                        probe_block,
                        seen: ResetEvidence::EmptyRange,
                        finalized_limit,
                    },
                    finalized_limit,
                );
            }
            if list[0].is_null() {
                return (
                    ResetProbe::Suspected {
                        probe_block,
                        seen: ResetEvidence::NullBlock,
                        finalized_limit,
                    },
                    finalized_limit,
                );
            }
            let Some(raw) = lez::state_bytes(&list[0]) else {
                return (
                    ResetProbe::Outage(Problem::new(
                        "unreachable",
                        format!("block {probe_block} from getBlockRange isn't readable bytes"),
                    )),
                    finalized_limit,
                );
            };
            if raw.len() > util::MAX_SINGLE_BLOCK_BYTES {
                return (
                    ResetProbe::Outage(Problem::new(
                        "unreachable",
                        format!("block {probe_block} from getBlockRange exceeds size limit"),
                    )),
                    finalized_limit,
                );
            }
            match expected {
                ExpectedBlock::Exact(want) => {
                    if raw.as_slice() == want {
                        ResetProbe::SameChain
                    } else {
                        ResetProbe::Suspected {
                            probe_block,
                            seen: ResetEvidence::DifferentBytes,
                            finalized_limit,
                        }
                    }
                }
                ExpectedBlock::Genesis(Some(want_hash)) => {
                    if util::sha256(&[&raw]) == want_hash {
                        ResetProbe::SameChain
                    } else {
                        ResetProbe::Suspected {
                            probe_block,
                            seen: ResetEvidence::DifferentBytes,
                            finalized_limit,
                        }
                    }
                }
                ExpectedBlock::Genesis(None) => {
                    // Legacy v1 cache without `genesis_hash` and without `genesis` in `blocks`:
                    // if `genesis` now contains `config_pda`, its bytes definitely changed.
                    if raw.windows(32).any(|w| w == cache.config_pda) {
                        ResetProbe::Suspected {
                            probe_block,
                            seen: ResetEvidence::DifferentBytes,
                            finalized_limit,
                        }
                    } else {
                        ResetProbe::SameChain
                    }
                }
            }
        }
        Ok(Value::Null) if probe_block > tip => ResetProbe::Suspected {
            probe_block,
            seen: ResetEvidence::NullBlock,
            finalized_limit,
        },
        Ok(_) => ResetProbe::Outage(Problem::new(
            "unreachable",
            "getBlockRange gave an unexpected reply".to_owned(),
        )),
    };
    (probe, finalized_limit)
}

/// Evaluates chain-reset verification for one deployment after a fresh `getLastBlockId` (`tip`):
/// - Paces probes to at most once per [`RESET_PROBE_INTERVAL_MS`] (30 s) per deployment.
/// - A first reset-like answer (`EmptyRange`, non-transient `Refused`, `NullBlock`, or
///   `DifferentBytes`) is recorded in memory as `shared.suspected_reset` without wiping the cache
///   and returns `WaitReading(SlowEndpoint)`.
/// - Confirms a reset only on a second agreeing probe >= 30 s later (for a block `<= tip` and
///   `<= finalized` when the chain reports a finalized block, or `genesis_block` when the new
///   chain's tip is below `genesis_block`).
/// - Any `SameChain` answer clears the suspicion; any `Outage` is reported as an outage without
///   wiping or confirming a reset.
fn check_chain_reset(
    rpc: &dyn LezRpc,
    shared: &mut SharedCache,
    tip: u64,
    genesis: u64,
    is_lagging: bool,
    allow_first_sync_check: bool,
) -> ResetCheckDecision {
    let next_block = shared.cache.as_ref().unwrap().next_block;
    let has_suspicion = shared.suspected_reset.is_some();
    let needs_first_sync = allow_first_sync_check && !shared.verified_this_process && next_block > genesis;
    if !is_lagging && !has_suspicion && !needs_first_sync {
        return ResetCheckDecision::Proceed { finalized_checked: false };
    }

    let now_ms = crate::retry::clock::now_ms();
    if let Some(last) = shared.last_probe_ms {
        if now_ms < last {
            shared.last_probe_ms = Some(now_ms);
        }
    }
    if let Some(sus) = shared.suspected_reset.as_mut() {
        if now_ms < sus.at_ms {
            sus.at_ms = now_ms;
        }
    }
    if let Some((_, first_ms)) = shared.stuck_finalized.as_mut() {
        if now_ms < *first_ms {
            *first_ms = now_ms;
        }
    }

    if shared
        .last_probe_ms
        .is_some_and(|last| now_ms.saturating_sub(last) < RESET_PROBE_INTERVAL_MS)
    {
        return ResetCheckDecision::WaitReading(ScanWaiting::SlowEndpoint);
    }

    let (mut probe, mut probe_finalized) = {
        let c = shared.cache.as_ref().unwrap();
        probe_chain_reset_inner(rpc, c, tip, false)
    };

    if let ResetProbe::NoFinalizedCandidate(fin) = probe {
        if is_lagging || has_suspicion {
            let stuck = shared
                .stuck_finalized
                .is_some_and(|(prev_fin, first_ms)| fin <= prev_fin && now_ms.saturating_sub(first_ms) >= RESET_PROBE_INTERVAL_MS);
            if stuck {
                // Finalized height did not advance across RESET_PROBE_INTERVAL_MS: fall back to
                // the two-read rule rather than waiting forever.
                let c = shared.cache.as_ref().unwrap();
                let (p2, f2) = probe_chain_reset_inner(rpc, c, tip, true);
                probe = p2;
                probe_finalized = f2.or(probe_finalized);
            } else {
                if shared.stuck_finalized.is_none_or(|(prev_fin, _)| fin > prev_fin) {
                    shared.stuck_finalized = Some((fin, now_ms));
                }
                shared.last_probe_ms = Some(now_ms);
                return ResetCheckDecision::WaitReading(ScanWaiting::SlowEndpoint);
            }
        } else {
            shared.stuck_finalized = None;
            shared.last_finalized = Some(fin);
            return ResetCheckDecision::Proceed { finalized_checked: true };
        }
    }

    match probe {
        ResetProbe::SameChain => {
            shared.verified_this_process = true;
            shared.suspected_reset = None;
            shared.stuck_finalized = None;
            shared.last_finalized = probe_finalized;
            shared.last_probe_ms = Some(now_ms);
            if is_lagging {
                ResetCheckDecision::WaitReading(ScanWaiting::SlowEndpoint)
            } else {
                ResetCheckDecision::Proceed { finalized_checked: true }
            }
        }
        ResetProbe::NoFinalizedCandidate(_) => {
            shared.last_probe_ms = Some(now_ms);
            ResetCheckDecision::WaitReading(ScanWaiting::SlowEndpoint)
        }
        ResetProbe::Outage(p) => {
            if is_lagging {
                shared.last_probe_ms = Some(now_ms);
            }
            ResetCheckDecision::WaitReading(waiting_for_probe_outage(&p))
        }
        ResetProbe::Suspected {
            probe_block,
            seen,
            finalized_limit,
        } => {
            shared.last_probe_ms = Some(now_ms);
            let ceiling = finalized_limit.map_or(tip, |fin| tip.min(fin));
            let eligible_block = probe_block <= ceiling || (tip < genesis && probe_block == genesis);
            let confirmed = eligible_block
                && shared
                    .suspected_reset
                    .as_ref()
                    .is_some_and(|prev| now_ms.saturating_sub(prev.at_ms) >= RESET_PROBE_INTERVAL_MS);
            if confirmed {
                shared.suspected_reset = None;
                shared.stuck_finalized = None;
                shared.last_finalized = None;
                shared.last_probe_ms = None;
                ResetCheckDecision::ConfirmedReset
            } else {
                if shared.suspected_reset.is_none() {
                    shared.suspected_reset = Some(SuspectedReset {
                        probe_block,
                        seen,
                        at_ms: now_ms,
                    });
                }
                ResetCheckDecision::WaitReading(ScanWaiting::SlowEndpoint)
            }
        }
    }
}

/// On a confirmed chain reset: saves a one-time backup copy of the old cache file beside `path`
/// (`<stem>.reset-<unix ms>.json`, mode 0600, deduplicated by content) and resets the cache to
/// the deployment's `genesis_block`.
fn apply_confirmed_reset(
    cache: &mut BlockCache,
    path: &Path,
    deployment: &str,
    config_pda: [u8; 32],
    genesis: u64,
) {
    if let Ok(raw) = std::fs::read(path) {
        let _ = util::backup_file_once(path, "reset", &raw);
    }
    *cache = BlockCache::empty(deployment, config_pda, genesis);
    let _ = cache.save(path);
}

fn resolve_finalized_for_reread(
    rpc: &dyn LezRpc,
    shared: &mut SharedCache,
    genesis: u64,
    tip: u64,
    finalized_checked: bool,
) -> Option<u64> {
    let next_block = shared.cache.as_ref().map_or(genesis, |c| c.next_block);
    if next_block <= genesis || next_block > tip {
        return shared.last_finalized;
    }
    if finalized_checked {
        return shared.last_finalized;
    }
    match query_finalized_block(rpc) {
        FinalizedQuery::Height(h) => {
            shared.last_finalized = Some(h);
            Some(h)
        }
        FinalizedQuery::NotReported => {
            shared.last_finalized = None;
            None
        }
        FinalizedQuery::Outage(_) => shared.last_finalized,
    }
}

fn waiting_for_probe_outage(p: &Problem) -> ScanWaiting {
    if p.code == "rate_limited" {
        ScanWaiting::RateLimited {
            seconds: clamp_retry_after(p.retry_after),
        }
    } else {
        ScanWaiting::SlowEndpoint
    }
}

/// Ensures module-wide reader state is cleaned up if the background reader thread panics.
struct ReaderThreadGuard {
    reader: Arc<BlockReader>,
    current_slot: Option<Arc<DeploymentSlot>>,
    finished: bool,
}

impl Drop for ReaderThreadGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.reader.pacer.set_wake_tx(None);
            let pending_slot = {
                let mut ctrl = self.reader.control.lock().unwrap_or_else(|e| e.into_inner());
                ctrl.active = None;
                ctrl.active_slot = None;
                ctrl.wake_tx = None;
                ctrl.thread_running = false;
                ctrl.pending.take().map(|p| p.slot)
            };
            if let Some(slot) = &self.current_slot {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.running = false;
                snap.yielding = false;
                snap.retry_until = None;
                if snap.error.is_none() {
                    snap.error = Some("the background Logos block reader stopped unexpectedly".to_owned());
                    snap.error_reported = false;
                }
            }
            if let Some(slot) = pending_slot {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.running = false;
                snap.yielding = false;
                snap.retry_until = None;
                if snap.error.is_none() {
                    snap.error = Some("the background Logos block reader stopped unexpectedly".to_owned());
                    snap.error_reported = false;
                }
            }
        }
    }
}

/// Single background reader thread loop for the whole module.
/// Runs one deployment to completion, error, or yield, then picks up any pending deployment.
fn run_reader_loop(reader: Arc<BlockReader>) {
    let mut guard = ReaderThreadGuard {
        reader: reader.clone(),
        current_slot: None,
        finished: false,
    };
    loop {
        let req = {
            let mut ctrl = reader.control.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(next) = ctrl.pending.take() {
                ctrl.active = Some(next.path.clone());
                ctrl.active_slot = Some(next.slot.clone());
                Some(next)
            } else {
                ctrl.active = None;
                ctrl.active_slot = None;
                ctrl.wake_tx = None;
                ctrl.thread_running = false;
                None
            }
        };
        let Some(req) = req else {
            guard.current_slot = None;
            guard.finished = true;
            return;
        };
        guard.current_slot = Some(req.slot.clone());
        run_single_deployment(&reader, req);
        guard.current_slot = None;
    }
}

fn run_single_deployment(reader: &Arc<BlockReader>, req: WorkerRequest) {
    let WorkerRequest {
        slot,
        path,
        deployment,
        config_pda,
        genesis,
        target_block,
        finalized,
        raw_rpc,
        reset_note: _,
    } = req;

    let mut shared = slot.cache.lock().unwrap_or_else(|e| e.into_inner());
    let cache = ensure_cache(&mut shared, &path, &deployment, config_pda, genesis, Some(target_block));
    let initial_next = cache.next_block;
    let start_block = head_reread_start(genesis, cache.next_block, target_block, finalized);
    let started = Instant::now();
    let elapsed_ms = || started.elapsed().as_millis() as u64;

    let mut scheduler = WorkerScheduler::new(start_block, target_block, config_pda, 0);

    let (work_tx, work_rx) = mpsc::channel::<(u64, u64, PacerPermit)>();
    let work_rx = Arc::new(Mutex::new(work_rx));
    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();

    // Register wake channel with both the reader controller (for preemption) and pacer (for permit release).
    let already_yielding = {
        let mut ctrl = reader.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.wake_tx = Some(event_tx.clone());
        ctrl.pending.as_ref().is_some_and(|p| p.path != path)
    };
    reader.pacer.set_wake_tx(Some(event_tx.clone()));
    if already_yielding {
        scheduler.request_yield();
    }

    let live_helpers = Arc::new(AtomicUsize::new(MAX_IN_FLIGHT));
    let mut helpers = Vec::with_capacity(MAX_IN_FLIGHT);
    for _ in 0..MAX_IN_FLIGHT {
        let rx = work_rx.clone();
        let tx = event_tx.clone();
        let rpc = raw_rpc.clone();
        let live = live_helpers.clone();
        helpers.push(std::thread::spawn(move || {
            struct HelperExitGuard {
                live: Arc<AtomicUsize>,
                tx: mpsc::Sender<WorkerEvent>,
            }
            impl Drop for HelperExitGuard {
                fn drop(&mut self) {
                    self.live.fetch_sub(1, Ordering::SeqCst);
                    let _ = self.tx.send(WorkerEvent::Wake);
                }
            }
            let _exit_guard = HelperExitGuard {
                live,
                tx: tx.clone(),
            };
            loop {
                let job = {
                    let g = rx.lock().unwrap_or_else(|e| e.into_inner());
                    g.recv()
                };
                let Ok((a, b, permit)) = job else { break };
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let out = rpc.call("getBlockRange", json!([a, b]));
                    if let Err(ref p) = out {
                        if p.code == "rate_limited" {
                            permit.note_rate_limited(p.retry_after);
                        } else {
                            drop(permit);
                        }
                    } else {
                        drop(permit);
                    }
                    out
                }));
                let out = match res {
                    Ok(out) => out,
                    Err(_) => Err(Problem::new(
                        "helper_panic",
                        format!("internal error while reading Logos blocks {a}..={b}"),
                    )),
                };
                if tx.send(WorkerEvent::Response(a, b, out)).is_err() {
                    break;
                }
            }
        }));
    }
    drop(event_tx);

    let sync_retry_until = |scheduler: &WorkerScheduler, now_ms: u64| -> Option<Instant> {
        scheduler
            .retry_wait_ms(now_ms)
            .and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)))
    };

    let apply_event = |ev: WorkerEvent, scheduler: &mut WorkerScheduler, cache: &mut BlockCache| {
        if let WorkerEvent::Response(a, b, res) = ev {
            let before_next = cache.next_block;
            let before_retried = scheduler.retried();
            let now_ms = elapsed_ms();
            let had_retry = scheduler.retry_wait_ms(now_ms).is_some();
            scheduler.on_response(a, b, res, cache, now_ms);
            let retry_until = sync_retry_until(scheduler, now_ms);
            if cache.next_block != before_next
                || scheduler.retried() != before_retried
                || had_retry
                || retry_until.is_some()
            {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.next_block = cache.next_block;
                snap.retried = scheduler.retried();
                snap.retry_until = retry_until;
            }
        }
    };

    let mut final_error: Option<String> = None;
    let mut yielded = false;

    loop {
        // Drain any events already ready before deciding the next step.
        while let Ok(ev) = event_rx.try_recv() {
            apply_event(ev, &mut scheduler, cache);
        }

        if reader.is_yield_requested(&path) {
            scheduler.request_yield();
        }

        match scheduler.next_work_step(cache, elapsed_ms()) {
            WorkStep::ReadyToDispatch => match reader.pacer.try_acquire() {
                AcquireResult::Acquired(permit) => {
                    let now_ms = elapsed_ms();
                    let (a, b) = scheduler.take_dispatch(now_ms);
                    let retry_until = sync_retry_until(&scheduler, now_ms);
                    {
                        let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                        snap.calls = scheduler.calls();
                        snap.retry_until = retry_until;
                    }
                    if work_tx.send((a, b, permit)).is_err() {
                        final_error = Some("background Logos block worker channel closed".to_owned());
                        break;
                    }
                }
                AcquireResult::Wait(dur) => {
                    let timeout = if scheduler.is_dirty() {
                        let since_save = elapsed_ms().saturating_sub(scheduler.last_save_ms());
                        let until_save = Duration::from_millis(SAVE_INTERVAL_MS.saturating_sub(since_save));
                        dur.min(until_save)
                    } else {
                        dur
                    };
                    if let Ok(ev) = event_rx.recv_timeout(timeout) {
                        apply_event(ev, &mut scheduler, cache);
                    }
                }
                AcquireResult::AtCapacity => {
                    if let Ok(ev) = event_rx.recv_timeout(Duration::from_millis(50)) {
                        apply_event(ev, &mut scheduler, cache);
                    }
                }
            },
            WorkStep::Wait(ms) => {
                let dur = Duration::from_millis(ms);
                let timeout = if scheduler.is_dirty() {
                    let since_save = elapsed_ms().saturating_sub(scheduler.last_save_ms());
                    let until_save = Duration::from_millis(SAVE_INTERVAL_MS.saturating_sub(since_save));
                    dur.min(until_save)
                } else {
                    dur
                };
                if let Ok(ev) = event_rx.recv_timeout(timeout) {
                    apply_event(ev, &mut scheduler, cache);
                }
            }
            WorkStep::WaitResult => {
                if scheduler.in_flight_count() == 0 {
                    final_error = Some("background Logos block reader had no work in flight".to_owned());
                    break;
                }
                if live_helpers.load(Ordering::SeqCst) == 0 {
                    final_error = Some("background Logos block worker stopped unexpectedly".to_owned());
                    break;
                }
                match event_rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(ev) => apply_event(ev, &mut scheduler, cache),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        final_error = Some("background Logos block worker stopped unexpectedly".to_owned());
                        break;
                    }
                }
            }
            WorkStep::Save => {
                if let Err(e) = cache.save(&path) {
                    final_error = Some(e);
                    break;
                }
                scheduler.mark_saved(elapsed_ms());
            }
            WorkStep::Done => {
                if scheduler.is_dirty() || !path.exists() {
                    if let Err(e) = cache.save(&path) {
                        final_error = Some(e);
                    }
                }
                break;
            }
            WorkStep::Yielded => {
                if scheduler.is_dirty() || !path.exists() {
                    let _ = cache.save(&path);
                }
                yielded = true;
                break;
            }
            WorkStep::Failed(err) => {
                if scheduler.is_dirty() {
                    let _ = cache.save(&path);
                }
                final_error = Some(err);
                break;
            }
        }
    }

    // Clear wake channels and shut down helper threads cleanly.
    reader.pacer.set_wake_tx(None);
    {
        let mut ctrl = reader.control.lock().unwrap_or_else(|e| e.into_inner());
        ctrl.wake_tx = None;
    }
    drop(work_tx);
    drop(event_rx);
    if yielded || final_error.is_none() {
        // All in-flight calls have already finished; join helper threads before handing off to B.
        for h in helpers {
            let _ = h.join();
        }
    }

    #[cfg(not(test))]
    {
        shared.last_range_ms = Some(wallet::clock::now_ms());
    }

    let final_next = shared.cache.as_ref().map_or(genesis, |c| c.next_block);
    if final_next > initial_next {
        shared.verified_this_process = true;
        shared.suspected_reset = None;
    }
    let final_calls = scheduler.calls();
    let final_retried = scheduler.retried();
    // Clear `ctrl.active` and publish the final status snapshot together under `reader.control`
    // (preserving lock order `slot.cache` -> `control` -> `slot.status`) so `enqueue_worker` can
    // never observe `snap.running == false` while `ctrl.active == Some(path)`.
    {
        let mut ctrl = reader.control.lock().unwrap_or_else(|e| e.into_inner());
        let self_requeued = ctrl.pending.as_ref().is_some_and(|p| p.path == path);
        ctrl.active = None;
        ctrl.active_slot = None;
        ctrl.wake_tx = None;
        let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
        snap.initialized = true;
        snap.genesis_block = genesis;
        snap.next_block = final_next;
        snap.target_block = target_block;
        snap.calls = final_calls;
        snap.retried = final_retried;
        snap.retry_until = None;
        if self_requeued {
            snap.running = true;
            snap.yielding = false;
            snap.paused_for_other = false;
            snap.paused_for_other_reported = false;
            snap.error = None;
            snap.error_reported = false;
        } else if yielded {
            snap.running = false;
            snap.yielding = false;
            snap.paused_for_other = true;
            snap.paused_for_other_reported = false;
            snap.error = None;
            snap.error_reported = false;
        } else {
            snap.running = false;
            snap.yielding = false;
            snap.paused_for_other = false;
            snap.paused_for_other_reported = false;
            snap.reset_note = None;
            snap.error = final_error;
            snap.error_reported = false;
        }
    }
}

fn reading_progress_from_snap(
    snap: &WorkerSnapshot,
    pacer: &BlockPacer,
    waiting_override: Option<ScanWaiting>,
) -> BlockScanProgress {
    let waiting = waiting_override.or_else(|| {
        if snap.yielding {
            Some(ScanWaiting::OtherBridge)
        } else {
            pacer
                .rate_limit_seconds_left()
                .map(|seconds| ScanWaiting::RateLimited { seconds })
                .or_else(|| {
                    snap.retry_seconds_left()
                        .map(|seconds| ScanWaiting::Retrying { seconds })
                })
        }
    });
    let mut progress = BlockScanProgress::new(snap.genesis_block, snap.next_block, snap.target_block)
        .with_stats(waiting, snap.calls, snap.retried);
    if let Some(note) = &snap.reset_note {
        progress = progress.with_note(note.clone());
    }
    progress
}

/// Status of `d`'s LEZ bridge-blocks cache (`lez_blocks_status()`).
///
/// - There is at most ONE background reader across the whole module.
/// - While `d`'s background worker runs, answers immediately from its shared status snapshot
///   (including live `waiting` reason and `calls`/`retried` counts) without waiting for the cache
///   writer lock.
/// - If `d` was paused because another deployment took the single background reader, the next
///   status answers `"reading"` with `d`'s saved progress and `waiting: {reason: "other_bridge"}`;
///   a subsequent call resumes `d` from its saved `next_block`.
/// - Otherwise reads the tip; if more than [`BACKGROUND_THRESHOLD`] (500) blocks behind, starts
///   the background reader (yielding any other running deployment cleanly first) and answers
///   `"reading"`; within 500 blocks answers `"done"`.
/// - Reports a worker's error once as `"error"`, and a subsequent call ("Try again") clears it
///   and retries from `next_block`.
pub fn status(
    patient_rpc: &dyn LezRpc,
    raw_rpc: Arc<dyn LezRpc + Send + Sync>,
    data_dir: &Path,
    d: &Deployment,
) -> Result<BlockCacheStatus, String> {
    let bridge = util::lez_account(&d.bridge_program)?;
    let config_pda = lez::pda(&bridge, &lez::CONFIG_SEED);
    let genesis = genesis_block(d);
    let path = cache_path(data_dir, &d.name, &config_pda);
    let reader = reader_for(data_dir);
    let slot = reader.get_slot(&path);

    let (known_next, known_target, prev_calls, prev_retried) = {
        let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
        if snap.running {
            return Ok(BlockCacheStatus {
                state: "reading",
                progress: reading_progress_from_snap(&snap, &reader.pacer, None),
                error: None,
            });
        }
        if snap.paused_for_other {
            if !snap.paused_for_other_reported {
                snap.paused_for_other_reported = true;
                return Ok(BlockCacheStatus {
                    state: "reading",
                    progress: reading_progress_from_snap(
                        &snap,
                        &reader.pacer,
                        Some(ScanWaiting::OtherBridge),
                    ),
                    error: None,
                });
            }
            snap.paused_for_other = false;
            snap.paused_for_other_reported = false;
        }
        if snap.error.is_some() {
            if !snap.error_reported {
                snap.error_reported = true;
                return Ok(BlockCacheStatus {
                    state: "error",
                    progress: BlockScanProgress::new(
                        snap.genesis_block,
                        snap.next_block,
                        snap.target_block,
                    )
                    .with_stats(None, snap.calls, snap.retried),
                    error: snap.error.clone(),
                });
            }
            snap.error = None;
            snap.error_reported = false;
        }
        (
            snap.initialized.then_some(snap.next_block),
            snap.initialized.then_some(snap.target_block),
            snap.calls,
            snap.retried,
        )
    };

    let tip = match patient_rpc.call("getLastBlockId", json!([])).and_then(|v| lez::parse_tip_height(&v)) {
        Ok(t) => t,
        Err(p) if p.code == "rate_limited" => {
            let nb = known_next.unwrap_or_else(|| BlockCache::load(&path, &d.name, config_pda, genesis).next_block);
            let target = known_target
                .unwrap_or_else(|| nb.saturating_sub(1))
                .max(nb.saturating_sub(1));
            return Ok(BlockCacheStatus {
                state: "reading",
                progress: BlockScanProgress::new(genesis, nb, target).with_stats(
                    Some(ScanWaiting::RateLimited { seconds: clamp_retry_after(p.retry_after) }),
                    prev_calls,
                    prev_retried,
                ),
                error: None,
            });
        }
        Err(p) if crate::retry::is_lez_retryable_outage(&p) => {
            let hit_threshold = {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                if snap.running {
                    return Ok(BlockCacheStatus {
                        state: "reading",
                        progress: reading_progress_from_snap(&snap, &reader.pacer, None),
                        error: None,
                    });
                }
                snap.tip_transient_failures = snap.tip_transient_failures.saturating_add(1);
                let hit = snap.tip_transient_failures >= TIP_TRANSIENT_ERROR_THRESHOLD;
                if hit {
                    snap.tip_transient_failures = 0;
                }
                hit
            };
            let nb = known_next.unwrap_or_else(|| BlockCache::load(&path, &d.name, config_pda, genesis).next_block);
            let target = known_target
                .unwrap_or_else(|| nb.saturating_sub(1))
                .max(nb.saturating_sub(1));
            if !hit_threshold {
                return Ok(BlockCacheStatus {
                    state: "reading",
                    progress: BlockScanProgress::new(genesis, nb, target)
                        .with_stats(Some(ScanWaiting::SlowEndpoint), prev_calls, prev_retried),
                    error: None,
                });
            }
            return Ok(BlockCacheStatus {
                state: "error",
                progress: BlockScanProgress::new(genesis, nb, target)
                    .with_stats(None, prev_calls, prev_retried),
                error: Some(p.message),
            });
        }
        Err(p) => {
            {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.tip_transient_failures = 0;
            }
            let nb = known_next.unwrap_or_else(|| BlockCache::load(&path, &d.name, config_pda, genesis).next_block);
            let target = known_target
                .unwrap_or_else(|| nb.saturating_sub(1))
                .max(nb.saturating_sub(1));
            return Ok(BlockCacheStatus {
                state: "error",
                progress: BlockScanProgress::new(genesis, nb, target)
                    .with_stats(None, prev_calls, prev_retried),
                error: Some(p.message),
            });
        }
    };

    // Reset consecutive transient tip-failure counter and re-check without waiting on the writer
    // lock in case another call started the worker while `getLastBlockId` was in flight.
    {
        let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
        snap.tip_transient_failures = 0;
        if snap.running {
            return Ok(BlockCacheStatus {
                state: "reading",
                progress: reading_progress_from_snap(&snap, &reader.pacer, None),
                error: None,
            });
        }
    }

    let started_next = {
        let mut shared = slot.cache.lock().unwrap_or_else(|e| e.into_inner());
        let _ = ensure_cache(&mut shared, &path, &d.name, config_pda, genesis, Some(tip));
        let (next_block, is_lagging, is_far) = {
            let c = shared.cache.as_ref().unwrap();
            let lagging = c.next_block > genesis && c.next_block > tip.saturating_add(1);
            let far = behind_blocks(c.next_block, tip) > BACKGROUND_THRESHOLD;
            (c.next_block, lagging, far)
        };
        let mut reset_detected = false;
        let finalized_checked = match check_chain_reset(raw_rpc.as_ref(), &mut shared, tip, genesis, is_lagging, is_far) {
            ResetCheckDecision::Proceed { finalized_checked } => finalized_checked,
            ResetCheckDecision::WaitReading(waiting) => {
                let target = tip.max(next_block.saturating_sub(1));
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.initialized = true;
                snap.genesis_block = genesis;
                snap.next_block = next_block;
                snap.target_block = target;
                snap.reset_note = None;
                return Ok(BlockCacheStatus {
                    state: "reading",
                    progress: BlockScanProgress::new(genesis, next_block, target)
                        .with_stats(Some(waiting), prev_calls, prev_retried),
                    error: None,
                });
            }
            ResetCheckDecision::ConfirmedReset => {
                let c = shared.cache.as_mut().unwrap();
                apply_confirmed_reset(c, &path, &d.name, config_pda, genesis);
                shared.verified_this_process = true;
                reset_detected = true;
                true
            }
        };
        let next_block = shared.cache.as_ref().unwrap().next_block;
        let is_far = behind_blocks(next_block, tip) > BACKGROUND_THRESHOLD;
        if is_far {
            // Check if already running (another caller beat us to the cache lock).
            {
                let snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                if snap.running {
                    return Ok(BlockCacheStatus {
                        state: "reading",
                        progress: reading_progress_from_snap(&snap, &reader.pacer, None),
                        error: None,
                    });
                }
            }
            let finalized = resolve_finalized_for_reread(
                raw_rpc.as_ref(),
                &mut shared,
                genesis,
                tip,
                finalized_checked,
            );
            let reset_note = reset_detected.then(|| CHAIN_RESTARTED_NOTE.to_owned());
            reader.enqueue_worker(
                WorkerRequest {
                    slot: slot.clone(),
                    path: path.clone(),
                    deployment: d.name.clone(),
                    config_pda,
                    genesis,
                    target_block: tip,
                    finalized,
                    raw_rpc,
                    reset_note,
                },
                next_block,
            );
            Some((next_block, reset_detected))
        } else {
            let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
            if snap.running {
                return Ok(BlockCacheStatus {
                    state: "reading",
                    progress: reading_progress_from_snap(&snap, &reader.pacer, None),
                    error: None,
                });
            }
            snap.initialized = true;
            snap.genesis_block = genesis;
            snap.next_block = next_block;
            snap.target_block = tip.max(genesis.saturating_sub(1));
            snap.paused_for_other = false;
            snap.paused_for_other_reported = false;
            snap.reset_note = None;
            snap.error = None;
            snap.error_reported = false;
            if reset_detected {
                return Ok(BlockCacheStatus {
                    state: "reading",
                    progress: BlockScanProgress::new(genesis, next_block, tip.max(genesis.saturating_sub(1)))
                        .with_note(CHAIN_RESTARTED_NOTE),
                    error: None,
                });
            }
            None
        }
    };

    if let Some((next_block, reset_detected)) = started_next {
        let waiting = reader
            .pacer
            .rate_limit_seconds_left()
            .map(|seconds| ScanWaiting::RateLimited { seconds });
        let mut progress = BlockScanProgress::new(genesis, next_block, tip).with_stats(waiting, 0, 0);
        if reset_detected {
            progress = progress.with_note(CHAIN_RESTARTED_NOTE);
        }
        return Ok(BlockCacheStatus {
            state: "reading",
            progress,
            error: None,
        });
    }

    let snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
    Ok(BlockCacheStatus {
        state: "done",
        progress: BlockScanProgress::new(genesis, snap.next_block, tip)
            .with_stats(None, snap.calls, snap.retried),
        error: None,
    })
}

/// Outcome of [`foreground_top_up`], distinguishing a budget pause from a transient RPC failure
/// that should hand over to the background reader.
enum TopUpOutcome {
    Done(BlockCache),
    BudgetExceeded(BlockScanProgress),
    TransientHandover(BlockScanProgress),
}

/// Foreground top-up helper executed while holding `slot.cache`.
/// Goes through the module-wide [`BlockPacer`] (shared start spacing, in-flight limit, and 429
/// pause with the background worker).
#[allow(clippy::too_many_arguments)]
fn foreground_top_up(
    raw_rpc: &dyn LezRpc,
    pacer: &Arc<BlockPacer>,
    cache: &mut BlockCache,
    path: &Path,
    config_pda: &[u8; 32],
    genesis: u64,
    tip: u64,
    finalized: Option<u64>,
    budget_ms: u64,
    last_range_ms: &mut Option<u64>,
    #[cfg(test)] use_stand_in_clock: bool,
) -> Result<TopUpOutcome, Problem> {
    let started_inst = Instant::now();
    #[cfg(test)]
    let started_ms = wallet::clock::now_ms();
    let mut calls = 0u64;
    let mut retried = 0u64;
    let mut dirty = false;
    let mut range_size = lez::MAX_RANGE;
    let mut too_large_ceiling: Option<(u64, u64)> = None;
    let mut fast_range_streak = 0u32;
    let mut cursor = head_reread_start(genesis, cache.next_block, tip, finalized);

    while cursor <= tip {
        let permit = {
            #[cfg(test)]
            let acq = if use_stand_in_clock {
                pacer.acquire_stand_in(started_ms, budget_ms, calls > 0, *last_range_ms)
            } else {
                pacer.acquire_blocking(started_inst, budget_ms, calls > 0)
            };
            #[cfg(not(test))]
            let acq = pacer.acquire_blocking(started_inst, budget_ms, calls > 0);

            match acq {
                BlockAcquire::Acquired(p) => p,
                BlockAcquire::BudgetExceeded => {
                    if dirty {
                        cache.save(path).map_err(|e| Problem::new("unreachable", e))?;
                    }
                    let waiting = pacer
                        .rate_limit_seconds_left()
                        .map(|seconds| ScanWaiting::RateLimited { seconds });
                    return Ok(TopUpOutcome::BudgetExceeded(
                        BlockScanProgress::new(genesis, cache.next_block, tip)
                            .with_stats(waiting, calls, retried),
                    ));
                }
            }
        };

        let a = cursor;
        let b = tip.min(a.saturating_add(range_size - 1));
        let call_inst = Instant::now();
        #[cfg(test)]
        let call_start_ms = wallet::clock::now_ms();
        let got = raw_rpc.call("getBlockRange", json!([a, b]));
        let now_clock = wallet::clock::now_ms();
        *last_range_ms = Some(now_clock);
        #[cfg(test)]
        let call_elapsed_ms = if use_stand_in_clock {
            now_clock.saturating_sub(call_start_ms)
        } else {
            call_inst.elapsed().as_millis() as u64
        };
        #[cfg(not(test))]
        let call_elapsed_ms = call_inst.elapsed().as_millis() as u64;
        calls += 1;

        let got = match got {
            Ok(v) => {
                drop(permit);
                v
            }
            Err(p) if p.code == "rate_limited" => {
                retried += 1;
                fast_range_streak = 0;
                #[cfg(test)]
                if use_stand_in_clock {
                    permit.note_rate_limited_stand_in(p.retry_after, wallet::clock::now_ms());
                } else {
                    permit.note_rate_limited(p.retry_after);
                }
                #[cfg(not(test))]
                permit.note_rate_limited(p.retry_after);
                continue;
            }
            Err(p) if p.code == "reply_too_large" => {
                drop(permit);
                fast_range_streak = 0;
                let span = b.saturating_sub(a).saturating_add(1);
                if span <= 1 {
                    if dirty {
                        let _ = cache.save(path);
                    }
                    return Err(Problem::new(
                        "reply_too_large",
                        format!("Logos block {a} is too large to read"),
                    ));
                }
                let half = (span / 2).max(1);
                range_size = range_size.min(half).max(1);
                too_large_ceiling = Some(match too_large_ceiling {
                    Some((prev_span, prev_end)) => (prev_span.max(span), prev_end.max(b)),
                    None => (span, b),
                });
                retried += 1;
                continue;
            }
            Err(p) if crate::retry::is_lez_retryable_outage(&p) => {
                drop(permit);
                if dirty {
                    cache.save(path).map_err(|e| Problem::new("unreachable", e))?;
                }
                return Ok(TopUpOutcome::TransientHandover(
                    BlockScanProgress::new(genesis, cache.next_block, tip)
                        .with_stats(Some(ScanWaiting::SlowEndpoint), calls, retried),
                ));
            }
            Err(p) => {
                drop(permit);
                if dirty {
                    let _ = cache.save(path);
                }
                return Err(p);
            }
        };

        let outcome = parse_range_response(a, b, &got, config_pda);
        if a == genesis {
            let read_genesis = matches!(
                outcome,
                RangeOutcome::Full { .. } | RangeOutcome::PartialErr { read_count: 1.., .. }
            );
            if read_genesis {
                if let Some(raw) = got
                    .as_array()
                    .and_then(|l| l.first())
                    .filter(|v| !v.is_null())
                    .and_then(lez::state_bytes)
                {
                    cache.genesis_hash = Some(util::sha256(&[&raw]));
                }
            }
        }
        match outcome {
            RangeOutcome::Full { end, bridge_blocks } => {
                cache.replace_range(a, end, bridge_blocks);
                dirty = true;
                match end.checked_add(1) {
                    Some(next) => cursor = next,
                    None => break,
                }
                if let Some((_, failed_end)) = too_large_ceiling {
                    if cursor > failed_end.saturating_add(TOO_LARGE_CEILING_BLOCKS) {
                        too_large_ceiling = None;
                    }
                }
                if call_elapsed_ms < FAST_REPLY_THRESHOLD_MS {
                    let max_range = too_large_ceiling
                        .map_or(lez::MAX_RANGE, |(largest_failed, _)| {
                            (largest_failed / 2).max(1).min(lez::MAX_RANGE)
                        });
                    if range_size < max_range {
                        fast_range_streak += 1;
                        if fast_range_streak >= FAST_REPLIES_FOR_RANGE_DOUBLE {
                            range_size = (range_size * 2).min(max_range);
                            fast_range_streak = 0;
                        }
                    }
                } else {
                    fast_range_streak = 0;
                }
                if end == tip {
                    break;
                }
            }
            RangeOutcome::PartialErr { read_count, bridge_blocks, error } => {
                if read_count > 0 {
                    let end = a.saturating_add(read_count - 1);
                    cache.replace_range(a, end, bridge_blocks);
                    dirty = true;
                }
                if dirty {
                    let _ = cache.save(path);
                }
                return Err(Problem::new("unreachable", error));
            }
            RangeOutcome::FatalErr { error } => {
                if dirty {
                    let _ = cache.save(path);
                }
                return Err(Problem::new("unreachable", error));
            }
        }
    }

    if dirty || !path.exists() {
        cache.save(path).map_err(|e| Problem::new("unreachable", e))?;
    }
    Ok(TopUpOutcome::Done(cache.clone()))
}

/// Foreground sync for `plan_redeem` and `redeem`:
/// - Reads the current tip in this call (never plans or proposes against an older tip).
/// - If a background worker is already running for this deployment (and not yielding), returns its
///   progress immediately without waiting on the writer lock.
/// - If the cache is more than [`BACKGROUND_THRESHOLD`] (500) blocks behind `tip`: starts the
///   module's single background reader (yielding any other deployment cleanly first) and returns
///   `SyncOutcome::Reading(progress)`.
/// - Otherwise: acquires the shared writer lock, tops up to `tip` in the foreground through the
///   same module-wide [`BlockPacer`] within `budget_ms`. On a transient failure, stops the
///   foreground part and hands over to the background reader (which retries), returning
///   `SyncOutcome::Reading(progress)` just as when the budget runs out.
/// - Returns `SyncOutcome::Done(cache)` only once `cache.next_block > tip`.
pub fn sync_foreground(
    patient_rpc: &dyn LezRpc,
    raw_rpc: Arc<dyn LezRpc + Send + Sync>,
    data_dir: &Path,
    d: &Deployment,
    budget_ms: u64,
    state: &mut SyncState,
) -> Result<SyncOutcome, Problem> {
    let bridge = util::lez_account(&d.bridge_program).map_err(|e| Problem::new("refused", e))?;
    let config_pda = lez::pda(&bridge, &lez::CONFIG_SEED);
    let genesis = genesis_block(d);
    let path = cache_path(data_dir, &d.name, &config_pda);
    let reader = reader_for(data_dir);
    let slot = reader.get_slot(&path);

    let tip = match patient_rpc.call("getLastBlockId", json!([])).and_then(|v| lez::parse_tip_height(&v)) {
        Ok(t) => t,
        Err(p) if p.code == "rate_limited" => {
            let (known_next, known_target, prev_calls, prev_retried) = {
                let snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                if snap.running {
                    return Ok(SyncOutcome::Reading(reading_progress_from_snap(
                        &snap,
                        &reader.pacer,
                        None,
                    )));
                }
                (
                    snap.initialized.then_some(snap.next_block),
                    snap.initialized.then_some(snap.target_block),
                    snap.calls,
                    snap.retried,
                )
            };
            let nb = known_next.unwrap_or_else(|| BlockCache::load(&path, &d.name, config_pda, genesis).next_block);
            let target = known_target
                .unwrap_or_else(|| nb.saturating_sub(1))
                .max(nb.saturating_sub(1));
            return Ok(SyncOutcome::Reading(
                BlockScanProgress::new(genesis, nb, target).with_stats(
                    Some(ScanWaiting::RateLimited { seconds: clamp_retry_after(p.retry_after) }),
                    prev_calls,
                    prev_retried,
                ),
            ));
        }
        Err(p) if crate::retry::is_lez_retryable_outage(&p) => {
            let (hit_threshold, known_next, known_target, prev_calls, prev_retried) = {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                if snap.running {
                    return Ok(SyncOutcome::Reading(reading_progress_from_snap(
                        &snap,
                        &reader.pacer,
                        None,
                    )));
                }
                snap.tip_transient_failures = snap.tip_transient_failures.saturating_add(1);
                let hit = snap.tip_transient_failures >= TIP_TRANSIENT_ERROR_THRESHOLD;
                if hit {
                    snap.tip_transient_failures = 0;
                }
                (
                    hit,
                    snap.initialized.then_some(snap.next_block),
                    snap.initialized.then_some(snap.target_block),
                    snap.calls,
                    snap.retried,
                )
            };
            if !hit_threshold {
                let nb = known_next.unwrap_or_else(|| BlockCache::load(&path, &d.name, config_pda, genesis).next_block);
                let target = known_target
                    .unwrap_or_else(|| nb.saturating_sub(1))
                    .max(nb.saturating_sub(1));
                return Ok(SyncOutcome::Reading(
                    BlockScanProgress::new(genesis, nb, target)
                        .with_stats(Some(ScanWaiting::SlowEndpoint), prev_calls, prev_retried),
                ));
            }
            return Err(p);
        }
        Err(p) => {
            let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
            snap.tip_transient_failures = 0;
            return Err(p);
        }
    };

    // Reset consecutive transient tip-failure counter; if a worker is already running for this
    // deployment (including while yielding), return its progress immediately without waiting on
    // `slot.cache`.
    {
        let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
        snap.tip_transient_failures = 0;
        if snap.running {
            let waiting = if snap.yielding {
                Some(ScanWaiting::OtherBridge)
            } else {
                reader
                    .pacer
                    .rate_limit_seconds_left()
                    .map(|seconds| ScanWaiting::RateLimited { seconds })
                    .or_else(|| {
                        snap.retry_seconds_left()
                            .map(|seconds| ScanWaiting::Retrying { seconds })
                    })
            };
            return Ok(SyncOutcome::Reading(
                BlockScanProgress::new(genesis, snap.next_block, tip)
                    .with_stats(waiting, snap.calls, snap.retried),
            ));
        }
    }

    let mut shared = slot.cache.lock().unwrap_or_else(|e| e.into_inner());
    let mut last_range = state.last_range_ms.or(shared.last_range_ms);
    let _ = ensure_cache(&mut shared, &path, &d.name, config_pda, genesis, Some(tip));
    let (next_block, is_lagging) = {
        let c = shared.cache.as_ref().unwrap();
        (c.next_block, c.next_block > genesis && c.next_block > tip.saturating_add(1))
    };
    let finalized_checked = match check_chain_reset(raw_rpc.as_ref(), &mut shared, tip, genesis, is_lagging, true) {
        ResetCheckDecision::Proceed { finalized_checked } => finalized_checked,
        ResetCheckDecision::WaitReading(waiting) => {
            let target = tip.max(next_block.saturating_sub(1));
            return Ok(SyncOutcome::Reading(
                BlockScanProgress::new(genesis, next_block, target).with_stats(Some(waiting), 0, 0),
            ));
        }
        ResetCheckDecision::ConfirmedReset => {
            let c = shared.cache.as_mut().unwrap();
            apply_confirmed_reset(c, &path, &d.name, config_pda, genesis);
            shared.verified_this_process = true;
            let target = tip.max(genesis.saturating_sub(1));
            if behind_blocks(genesis, tip) > BACKGROUND_THRESHOLD {
                reader.enqueue_worker(
                    WorkerRequest {
                        slot: slot.clone(),
                        path: path.clone(),
                        deployment: d.name.clone(),
                        config_pda,
                        genesis,
                        target_block: tip,
                        finalized: None,
                        raw_rpc,
                        reset_note: Some(CHAIN_RESTARTED_NOTE.to_owned()),
                    },
                    genesis,
                );
            } else {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.initialized = true;
                snap.genesis_block = genesis;
                snap.next_block = genesis;
                snap.target_block = target;
                snap.paused_for_other = false;
                snap.paused_for_other_reported = false;
                snap.reset_note = None;
                snap.error = None;
                snap.error_reported = false;
            }
            return Ok(SyncOutcome::Reading(
                BlockScanProgress::new(genesis, genesis, target).with_note(CHAIN_RESTARTED_NOTE),
            ));
        }
    };
    let finalized = resolve_finalized_for_reread(
        raw_rpc.as_ref(),
        &mut shared,
        genesis,
        tip,
        finalized_checked,
    );
    let cache = shared.cache.as_mut().unwrap();
    if behind_blocks(cache.next_block, tip) > BACKGROUND_THRESHOLD {
        let next_block = cache.next_block;
        {
            let snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
            if snap.running {
                let waiting = if snap.yielding {
                    Some(ScanWaiting::OtherBridge)
                } else {
                    reader
                        .pacer
                        .rate_limit_seconds_left()
                        .map(|seconds| ScanWaiting::RateLimited { seconds })
                        .or_else(|| {
                            snap.retry_seconds_left()
                                .map(|seconds| ScanWaiting::Retrying { seconds })
                        })
                };
                return Ok(SyncOutcome::Reading(
                    BlockScanProgress::new(genesis, snap.next_block, tip)
                        .with_stats(waiting, snap.calls, snap.retried),
                ));
            }
        }
        reader.enqueue_worker(
            WorkerRequest {
                slot: slot.clone(),
                path: path.clone(),
                deployment: d.name.clone(),
                config_pda,
                genesis,
                target_block: tip,
                finalized,
                raw_rpc,
                reset_note: None,
            },
            next_block,
        );
        let waiting = reader
            .pacer
            .rate_limit_seconds_left()
            .map(|seconds| ScanWaiting::RateLimited { seconds });
        Ok(SyncOutcome::Reading(
            BlockScanProgress::new(genesis, next_block, tip).with_stats(waiting, 0, 0),
        ))
    } else {
        #[cfg(test)]
        let use_stand_in = state.budget_override_ms.is_some();
        let res = foreground_top_up(
            raw_rpc.as_ref(),
            &reader.pacer,
            cache,
            &path,
            &config_pda,
            genesis,
            tip,
            finalized,
            budget_ms,
            &mut last_range,
            #[cfg(test)]
            use_stand_in,
        );
        let next_block = cache.next_block;
        if next_block > genesis {
            shared.verified_this_process = true;
        }
        state.last_range_ms = last_range;
        shared.last_range_ms = last_range;
        match res {
            Ok(TopUpOutcome::TransientHandover(progress)) => {
                reader.enqueue_worker(
                    WorkerRequest {
                        slot: slot.clone(),
                        path: path.clone(),
                        deployment: d.name.clone(),
                        config_pda,
                        genesis,
                        target_block: tip,
                        finalized,
                        raw_rpc,
                        reset_note: None,
                    },
                    next_block,
                );
                Ok(SyncOutcome::Reading(progress))
            }
            Ok(TopUpOutcome::Done(done_cache)) => {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.initialized = true;
                snap.genesis_block = genesis;
                snap.next_block = next_block;
                snap.target_block = tip;
                snap.paused_for_other = false;
                snap.paused_for_other_reported = false;
                snap.error = None;
                snap.error_reported = false;
                Ok(SyncOutcome::Done(done_cache))
            }
            Ok(TopUpOutcome::BudgetExceeded(progress)) => {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.initialized = true;
                snap.genesis_block = genesis;
                snap.next_block = next_block;
                snap.target_block = tip;
                snap.paused_for_other = false;
                snap.paused_for_other_reported = false;
                snap.error = None;
                snap.error_reported = false;
                Ok(SyncOutcome::Reading(progress))
            }
            Err(p) => {
                let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
                snap.initialized = true;
                snap.genesis_block = genesis;
                snap.next_block = next_block;
                snap.target_block = tip;
                snap.paused_for_other = false;
                snap.paused_for_other_reported = false;
                Err(p)
            }
        }
    }
}

/// Syncs `d`'s LEZ bridge-blocks cache to the current tip within `budget_ms` in the foreground,
/// pacing `getBlockRange` through the module-wide [`BlockPacer`] behind the deployment's shared
/// writer lock.
///
/// - Never moves `next_block` past a block that wasn't read.
/// - Saves progress whenever the time budget is hit or a transient error occurs (returning
///   `Ok(SyncOutcome::Reading(..))`), or a real RPC error occurs (returning `Err(Problem)` so
///   callers fail closed).
#[cfg_attr(not(test), allow(dead_code))]
pub fn sync(
    rpc: &dyn LezRpc,
    data_dir: &Path,
    d: &Deployment,
    budget_ms: u64,
    state: &mut SyncState,
) -> Result<SyncOutcome, Problem> {
    let bridge = util::lez_account(&d.bridge_program).map_err(|e| Problem::new("refused", e))?;
    let config_pda = lez::pda(&bridge, &lez::CONFIG_SEED);
    let genesis = genesis_block(d);
    let path = cache_path(data_dir, &d.name, &config_pda);
    let reader = reader_for(data_dir);
    let slot = reader.get_slot(&path);

    let tip_val = rpc.call("getLastBlockId", json!([]))?;
    let tip = lez::parse_tip_height(&tip_val)?;

    let mut shared = slot.cache.lock().unwrap_or_else(|e| e.into_inner());
    let mut last_range = state.last_range_ms;
    let _ = ensure_cache(&mut shared, &path, &d.name, config_pda, genesis, Some(tip));
    let (next_block, is_lagging) = {
        let c = shared.cache.as_ref().unwrap();
        (c.next_block, c.next_block > genesis && c.next_block > tip.saturating_add(1))
    };
    let finalized_checked = match check_chain_reset(rpc, &mut shared, tip, genesis, is_lagging, true) {
        ResetCheckDecision::Proceed { finalized_checked } => finalized_checked,
        ResetCheckDecision::WaitReading(waiting) => {
            let target = tip.max(next_block.saturating_sub(1));
            return Ok(SyncOutcome::Reading(
                BlockScanProgress::new(genesis, next_block, target).with_stats(Some(waiting), 0, 0),
            ));
        }
        ResetCheckDecision::ConfirmedReset => {
            let c = shared.cache.as_mut().unwrap();
            apply_confirmed_reset(c, &path, &d.name, config_pda, genesis);
            shared.verified_this_process = true;
            let target = tip.max(genesis.saturating_sub(1));
            let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
            snap.initialized = true;
            snap.genesis_block = genesis;
            snap.next_block = genesis;
            snap.target_block = target;
            return Ok(SyncOutcome::Reading(
                BlockScanProgress::new(genesis, genesis, target).with_note(CHAIN_RESTARTED_NOTE),
            ));
        }
    };
    let finalized = resolve_finalized_for_reread(rpc, &mut shared, genesis, tip, finalized_checked);
    let cache = shared.cache.as_mut().unwrap();
    let res = foreground_top_up(
        rpc,
        &reader.pacer,
        cache,
        &path,
        &config_pda,
        genesis,
        tip,
        finalized,
        budget_ms,
        &mut last_range,
        #[cfg(test)]
        true,
    )
    .map(|o| match o {
        TopUpOutcome::Done(c) => SyncOutcome::Done(c),
        TopUpOutcome::BudgetExceeded(p) | TopUpOutcome::TransientHandover(p) => SyncOutcome::Reading(p),
    });
    let next_block = cache.next_block;
    if next_block > genesis {
        shared.verified_this_process = true;
    }
    state.last_range_ms = last_range;
    shared.last_range_ms = last_range;
    {
        let mut snap = slot.status.lock().unwrap_or_else(|e| e.into_inner());
        snap.initialized = true;
        snap.genesis_block = genesis;
        snap.next_block = next_block;
        snap.target_block = tip;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct MockLez {
        tip: Mutex<u64>,
        blocks: Mutex<HashMap<u64, Vec<u8>>>,
        fail_at: Mutex<Option<u64>>,
        short_at: Mutex<Option<(u64, usize)>>,
        ranges: Mutex<Vec<(u64, u64)>>,
    }

    impl MockLez {
        fn new(tip: u64) -> Self {
            MockLez {
                tip: Mutex::new(tip),
                blocks: Mutex::new(HashMap::new()),
                fail_at: Mutex::new(None),
                short_at: Mutex::new(None),
                ranges: Mutex::new(Vec::new()),
            }
        }
    }

    impl LezRpc for MockLez {
        fn describe(&self) -> String {
            "mock-lez".into()
        }
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            match method {
                "getLastBlockId" => Ok(json!(*self.tip.lock().unwrap())),
                "getBlockRange" => {
                    let a = params[0].as_u64().unwrap();
                    let b = params[1].as_u64().unwrap();
                    assert!(b >= a && b - a < lez::MAX_RANGE);
                    self.ranges.lock().unwrap().push((a, b));
                    if self.fail_at.lock().unwrap().is_some_and(|at| a <= at && at <= b) {
                        return Err(Problem::new("unreachable", "mock rpc error mid-sync".to_owned()));
                    }
                    let short = self.short_at.lock().unwrap().and_then(|(at, n)| if a <= at && at <= b { Some(n) } else { None });
                    let blocks = self.blocks.lock().unwrap();
                    let count = short.unwrap_or((b - a + 1) as usize);
                    let arr: Vec<Value> = (a..a + count as u64)
                        .map(|i| {
                            let bytes = blocks.get(&i).cloned().unwrap_or_else(|| vec![0xaa, 0xbb]);
                            Value::from(bytes.into_iter().map(|x| json!(x)).collect::<Vec<_>>())
                        })
                        .collect();
                    Ok(Value::Array(arr))
                }
                other => Err(Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    fn v5_dep() -> Deployment {
        config::builtin("bridge-test-network-v5").unwrap()
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lez-blocks-{tag}-{}-{}", std::process::id(), util::now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sync_paces_ranges_saves_reading_progress_and_resumes_only_new_blocks() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d); // 11598
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("pace-resume");

        let e1 = [0x11u8; 32];
        let e2 = [0x22u8; 32];
        let rpc = MockLez::new(genesis + 349); // 350 blocks => 4 ranges of 100/100/100/50
        {
            let mut m = rpc.blocks.lock().unwrap();
            let mut b1 = vec![0x01; 8];
            b1.extend_from_slice(&pda);
            b1.extend_from_slice(&e1);
            b1.extend_from_slice(&e2);
            m.insert(genesis + 15, b1);
            // A block containing e2 WITHOUT the bridge config PDA is ignored (not a bridge block).
            m.insert(genesis + 25, vec![0x99; 40]);
        }

        let mut state = SyncState::default();
        // Budget 1000 ms with 500 ms pacing => 2 ranges (200 blocks), then returns Reading.
        let first = sync(&rpc, &dir, &d, 1_000, &mut state).unwrap();
        match first {
            SyncOutcome::Reading(p) => {
                assert_eq!(p.scanned, 200);
                assert_eq!(p.total, 350);
                assert_eq!(p.next_block, genesis + 200);
                assert_eq!(p.target_block, genesis + 349);
            }
            SyncOutcome::Done(_) => panic!("expected Reading on 1s budget"),
        }
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis, genesis + 99), (genesis + 100, genesis + 199)]);
        assert_eq!(wallet::stand_in::slept(), vec![MIN_RANGE_INTERVAL_MS]);

        // Second sync finishes the remaining 150 blocks without re-reading earlier ones.
        let second = sync(&rpc, &dir, &d, 8_000, &mut state).unwrap();
        let cache = match second {
            SyncOutcome::Done(c) => c,
            SyncOutcome::Reading(_) => panic!("expected Done"),
        };
        assert_eq!(cache.next_block, genesis + 350);
        assert_eq!(cache.blocks.len(), 1);
        assert_eq!(cache.blocks[0].block, genesis + 15);
        assert_eq!(cache.find_commitment(&e1), Some(genesis + 15));
        assert_eq!(cache.find_commitment(&e2), Some(genesis + 15));
        assert_eq!(
            *rpc.ranges.lock().unwrap(),
            vec![
                (genesis, genesis + 99),
                (genesis + 100, genesis + 199),
                (genesis + 200 - HEAD_REREAD_BLOCKS, genesis + 299 - HEAD_REREAD_BLOCKS),
                (genesis + 300 - HEAD_REREAD_BLOCKS, genesis + 349),
            ]
        );
        // Every call after the first waited at least 500 ms.
        assert_eq!(wallet::stand_in::slept(), vec![500, 500, 500]);

        // Advance tip by 25 blocks: resumed sync re-reads HEAD_REREAD_BLOCKS head blocks plus the 25 new blocks in one call.
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 374;
        let third = sync(&rpc, &dir, &d, 8_000, &mut state).unwrap();
        let cache3 = match third {
            SyncOutcome::Done(c) => c,
            SyncOutcome::Reading(_) => panic!("expected Done"),
        };
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 350 - HEAD_REREAD_BLOCKS, genesis + 374)]);
        assert_eq!(cache3.next_block, genesis + 375);
        // E2 from the earlier cached block is still present.
        assert_eq!(cache3.find_commitment(&e2), Some(genesis + 15));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rpc_error_or_short_reply_never_advances_next_block_past_last_read() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("err-mid");

        let rpc = MockLez::new(genesis + 249);
        *rpc.fail_at.lock().unwrap() = Some(genesis + 150);
        let mut state = SyncState::default();
        let err = sync(&rpc, &dir, &d, 8_000, &mut state).unwrap_err();
        assert_eq!(err.code, "unreachable");

        // Cache saved up to genesis + 100 (the first range succeeded, second range failed).
        let path = cache_path(&dir, &d.name, &pda);
        let loaded = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(loaded.next_block, genesis + 100);

        // Short reply on range [genesis+100-HEAD_REREAD_BLOCKS .. genesis+199-HEAD_REREAD_BLOCKS]
        // returning only 37 blocks: next_block stops at genesis + 137 - HEAD_REREAD_BLOCKS and returns an error.
        *rpc.fail_at.lock().unwrap() = None;
        *rpc.short_at.lock().unwrap() = Some((genesis + 100, 37));
        let err2 = sync(&rpc, &dir, &d, 8_000, &mut state).unwrap_err();
        assert!(err2.message.contains("37 of 100"), "{}", err2.message);
        let loaded2 = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(loaded2.next_block, genesis + 137 - HEAD_REREAD_BLOCKS);

        let _ = std::fs::remove_dir_all(dir);
    }

    fn ok_range_value(a: u64, b: u64, blocks: &HashMap<u64, Vec<u8>>) -> Value {
        let arr: Vec<Value> = (a..=b)
            .map(|i| {
                let bytes = blocks.get(&i).cloned().unwrap_or_else(|| vec![0xaa, 0xbb]);
                Value::from(bytes.into_iter().map(|x| json!(x)).collect::<Vec<_>>())
            })
            .collect();
        Value::Array(arr)
    }

    /// Drives `n` sequential fast (100 ms) replies through `sched` so concurrency ramps up
    /// (3 replies => max_in_flight 2; 6 replies => max_in_flight 3), returning the next ready `now_ms`.
    fn warm_up_scheduler(
        sched: &mut WorkerScheduler,
        cache: &mut BlockCache,
        n: usize,
        mut now_ms: u64,
        starts: &mut Vec<(u64, u64, u64)>,
    ) -> u64 {
        let empty = HashMap::new();
        for i in 0..n {
            if i > 0 {
                now_ms += MIN_RANGE_INTERVAL_MS;
            }
            if sched.is_dirty() && now_ms.saturating_sub(sched.last_save_ms()) >= SAVE_INTERVAL_MS {
                assert_eq!(sched.next_action(cache, now_ms), WorkerAction::Save);
                sched.mark_saved(now_ms);
            }
            let (a, b) = match sched.next_action(cache, now_ms) {
                WorkerAction::Dispatch(a, b) => (a, b),
                other => panic!("expected Dispatch during warm-up step {i}, got {other:?}"),
            };
            starts.push((now_ms, a, b));
            sched.on_response(a, b, Ok(ok_range_value(a, b, &empty)), cache, now_ms + 100);
        }
        now_ms + MIN_RANGE_INTERVAL_MS
    }

    #[test]
    fn scheduler_starts_at_least_500ms_apart_at_most_3_in_flight_and_pauses_on_429() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 1_199; // 6 warm-up ranges + 6 test ranges of 100 blocks
        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let empty = HashMap::new();

        let mut starts: Vec<(u64, u64, u64)> = Vec::new();
        let mut max_in_flight = 0usize;

        // Warm up with 6 fast (< 3 s) replies so allowed concurrency reaches MAX_IN_FLIGHT (3).
        let after_warm = warm_up_scheduler(&mut sched, &mut cache, 6, wallet::clock::now_ms(), &mut starts);
        wallet::stand_in::advance_ms(after_warm - wallet::clock::now_ms());
        assert_eq!(sched.max_in_flight(wallet::clock::now_ms()), MAX_IN_FLIGHT);
        let base = genesis + 600;
        assert_eq!(cache.next_block, base);

        // range 1 dispatches immediately.
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base, base + 99));
        starts.push((wallet::clock::now_ms(), base, base + 99));
        max_in_flight = max_in_flight.max(sched.in_flight_count());

        // Still at same timestamp: must wait 500 ms before starting range 2.
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Wait(500));

        // +500 ms: range 2 dispatches.
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 100, base + 199));
        starts.push((wallet::clock::now_ms(), base + 100, base + 199));
        max_in_flight = max_in_flight.max(sched.in_flight_count());

        // +1000 ms: range 3 dispatches (now 3 in flight).
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 200, base + 299));
        starts.push((wallet::clock::now_ms(), base + 200, base + 299));
        max_in_flight = max_in_flight.max(sched.in_flight_count());
        assert_eq!(sched.in_flight_count(), 3);

        // +1500 ms: 500 ms passed, but 3 are STILL in flight -> WaitResult, never a 4th start!
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::WaitResult);

        // Complete range 1 -> range 4 can start now (500 ms after range 3).
        sched.on_response(base, base + 99, Ok(ok_range_value(base, base + 99, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(cache.next_block, base + 100);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 300, base + 399));
        starts.push((wallet::clock::now_ms(), base + 300, base + 399));
        max_in_flight = max_in_flight.max(sched.in_flight_count());

        // Complete range 2 after +200 ms -> only 200 ms since range 4 started, must wait 300 ms.
        wallet::stand_in::advance_ms(200);
        sched.on_response(base + 100, base + 199, Ok(ok_range_value(base + 100, base + 199, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(cache.next_block, base + 200);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Wait(300));

        // Range 3 gets HTTP 429 with Retry-After: 4 -> pauses EVERY new start for 4000 ms.
        let mut p429 = Problem::new("rate_limited", "slow down".to_owned());
        p429.retry_after = Some(4);
        sched.on_response(base + 200, base + 299, Err(p429), &mut cache, wallet::clock::now_ms());
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Wait(4_000));

        // Advance 3999 ms: still 1 ms left in Retry-After pause.
        wallet::stand_in::advance_ms(3_999);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Wait(1));

        // Advance 1 ms: retried range 3 dispatches again.
        wallet::stand_in::advance_ms(1);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 200, base + 299));
        starts.push((wallet::clock::now_ms(), base + 200, base + 299));
        max_in_flight = max_in_flight.max(sched.in_flight_count());

        // Range 3 gets HTTP 429 with NO Retry-After -> pauses EVERY new start for 10 s.
        wallet::stand_in::advance_ms(300);
        let p429_default = Problem::new("rate_limited", "slow down".to_owned());
        sched.on_response(base + 200, base + 299, Err(p429_default), &mut cache, wallet::clock::now_ms());
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Wait(10_000));

        // Advance 10 s: >= SAVE_INTERVAL_MS since t = 0 and dirty => Save first!
        wallet::stand_in::advance_ms(10_000);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Save);
        sched.mark_saved(wallet::clock::now_ms());

        // Immediately after saving, range 3 dispatches again.
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 200, base + 299));
        starts.push((wallet::clock::now_ms(), base + 200, base + 299));

        // Finish range 3, range 4, then dispatch and finish ranges 5 and 6.
        sched.on_response(base + 200, base + 299, Ok(ok_range_value(base + 200, base + 299, &empty)), &mut cache, wallet::clock::now_ms());
        sched.on_response(base + 300, base + 399, Ok(ok_range_value(base + 300, base + 399, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(cache.next_block, base + 400);

        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 400, base + 499));
        starts.push((wallet::clock::now_ms(), base + 400, base + 499));

        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 500, base + 599));
        starts.push((wallet::clock::now_ms(), base + 500, base + 599));

        sched.on_response(base + 400, base + 499, Ok(ok_range_value(base + 400, base + 499, &empty)), &mut cache, wallet::clock::now_ms());
        sched.on_response(base + 500, base + 599, Ok(ok_range_value(base + 500, base + 599, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Done);
        assert_eq!(cache.next_block, base + 600);

        assert_eq!(max_in_flight, 3);
        for w in starts.windows(2) {
            assert!(w[1].0 - w[0].0 >= MIN_RANGE_INTERVAL_MS, "starts too close: {:?} -> {:?}", w[0], w[1]);
        }
    }

    #[test]
    fn scheduler_out_of_order_finishes_do_not_advance_next_block_until_earlier_ranges_arrive() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let base = genesis + 600;
        let e2 = [0x22u8; 32];
        let e3 = [0x33u8; 32];
        let mut blk_map = HashMap::new();
        let mut b2 = vec![0x01; 4];
        b2.extend_from_slice(&pda);
        b2.extend_from_slice(&e2);
        blk_map.insert(base + 150, b2);
        let mut b3 = vec![0x02; 4];
        b3.extend_from_slice(&pda);
        b3.extend_from_slice(&e3);
        blk_map.insert(base + 250, b3);

        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, base + 299, pda, 0);
        let mut starts = Vec::new();
        let t = warm_up_scheduler(&mut sched, &mut cache, 6, 0, &mut starts);
        assert_eq!(cache.next_block, base);
        assert_eq!(sched.max_in_flight(t), MAX_IN_FLIGHT);

        assert_eq!(sched.next_action(&cache, t), WorkerAction::Dispatch(base, base + 99));
        assert_eq!(sched.next_action(&cache, t + 500), WorkerAction::Dispatch(base + 100, base + 199));
        assert_eq!(sched.next_action(&cache, t + 1_000), WorkerAction::Dispatch(base + 200, base + 299));

        // Range 3 finishes first: next_block MUST stay at base, no block recorded yet.
        sched.on_response(base + 200, base + 299, Ok(ok_range_value(base + 200, base + 299, &blk_map)), &mut cache, t + 1_100);
        assert_eq!(cache.next_block, base);
        assert!(cache.blocks.is_empty());

        // Range 2 finishes second: next_block MUST still stay at base.
        sched.on_response(base + 100, base + 199, Ok(ok_range_value(base + 100, base + 199, &blk_map)), &mut cache, t + 1_200);
        assert_eq!(cache.next_block, base);
        assert!(cache.blocks.is_empty());

        // Range 1 finishes third: all three contiguous ranges apply in block order!
        sched.on_response(base, base + 99, Ok(ok_range_value(base, base + 99, &blk_map)), &mut cache, t + 1_300);
        assert_eq!(cache.next_block, base + 300);
        assert_eq!(cache.find_commitment(&e2), Some(base + 150));
        assert_eq!(cache.find_commitment(&e3), Some(base + 250));
        assert_eq!(sched.next_action(&cache, t + 1_300), WorkerAction::Done);
    }

    #[test]
    fn scheduler_error_midway_keeps_unbroken_run_and_never_counts_later_ranges() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let empty = HashMap::new();
        let base = genesis + 600;

        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, base + 499, pda, 0);
        let mut starts = Vec::new();
        let t = warm_up_scheduler(&mut sched, &mut cache, 6, 0, &mut starts);
        assert_eq!(cache.next_block, base);

        assert_eq!(sched.next_action(&cache, t), WorkerAction::Dispatch(base, base + 99));
        assert_eq!(sched.next_action(&cache, t + 500), WorkerAction::Dispatch(base + 100, base + 199));
        assert_eq!(sched.next_action(&cache, t + 1_000), WorkerAction::Dispatch(base + 200, base + 299));

        // Range 3 returns OK early, Range 2 fails with fatal error while Range 1 is still in flight.
        sched.on_response(base + 200, base + 299, Ok(ok_range_value(base + 200, base + 299, &empty)), &mut cache, t + 1_100);
        sched.on_response(base + 100, base + 199, Err(Problem::new("unreachable", "mid-way boom".to_owned())), &mut cache, t + 1_200);
        // Must wait for earlier in-flight Range 1 and MUST NOT dispatch Range 4!
        assert_eq!(sched.next_action(&cache, t + 1_500), WorkerAction::WaitResult);
        assert_eq!(cache.next_block, base);

        // Range 1 finishes OK -> unbroken run advances to base + 100, then stops with Range 2's error.
        sched.on_response(base, base + 99, Ok(ok_range_value(base, base + 99, &empty)), &mut cache, t + 1_600);
        assert_eq!(cache.next_block, base + 100);
        assert_eq!(sched.next_action(&cache, t + 1_600), WorkerAction::Failed("mid-way boom".to_owned()));
    }

    #[test]
    fn round_6_cache_file_still_loads_and_status_answers_done_within_500_blocks() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r6-compat");
        let path = cache_path(&dir, &d.name, &pda);

        let e = [0x77u8; 32];
        let mut raw = vec![0xab; 10];
        raw.extend_from_slice(&pda);
        raw.extend_from_slice(&e);
        // Exact round 6 JSON format.
        let r6_doc = json!({
            "version": 1,
            "deployment": d.name,
            "config_pda": lez::b58(&pda),
            "genesis_block": genesis,
            "next_block": genesis + 1_000,
            "blocks": [
                { "block": genesis + 42, "bytes": to_hex(&raw) }
            ]
        });
        util::write_private(&path, r6_doc.to_string().as_bytes()).unwrap();

        let loaded = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(loaded.next_block, genesis + 1_000);
        assert_eq!(loaded.blocks.len(), 1);
        assert_eq!(loaded.find_commitment(&e), Some(genesis + 42));

        // Tip is 500 blocks ahead of next_block (genesis + 1499 -> 500 unread blocks, <= 500):
        // status() answers "done" with progress populated and zero getBlockRange calls.
        let rpc = Arc::new(MockLez::new(genesis + 1_499));
        let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st.state, "done");
        assert_eq!(st.error, None);
        assert_eq!(st.progress.next_block, genesis + 1_000);
        assert_eq!(st.progress.target_block, genesis + 1_499);
        assert_eq!(st.progress.scanned, 1_000);
        assert_eq!(st.progress.total, 1_500);
        assert!(rpc.ranges.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn worker_error_midway_keeps_unbroken_run_reports_in_status_and_resumes_on_retry() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("worker-err-status");

        // 600 unread blocks (> 500) => starts background worker; fail on range 2 (at genesis + 150).
        let rpc = Arc::new(MockLez::new(genesis + 599));
        *rpc.fail_at.lock().unwrap() = Some(genesis + 150);

        let st0 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st0.state, "reading");

        let deadline = Instant::now() + Duration::from_secs(15);
        let st_err = loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if st.state != "reading" {
                break st;
            }
            assert!(Instant::now() < deadline, "timed out waiting for worker error");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_err.state, "error");
        assert!(st_err.error.as_deref().unwrap_or("").contains("mock rpc error"), "{st_err:?}");
        assert_eq!(st_err.progress.next_block, genesis + 100);

        // On-disk cache kept the unbroken run through genesis + 99 (next_block == genesis + 100).
        let path = cache_path(&dir, &d.name, &pda);
        let saved = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(saved.next_block, genesis + 100);

        // Clear the error and call status() again ("Try again"): resumes from genesis + 100!
        // Note: 500 blocks remaining (genesis + 100 ..= genesis + 599) => within 500 => "done"!
        // Advance tip by 100 more so 600 blocks remain and it restarts the worker from genesis + 100.
        *rpc.fail_at.lock().unwrap() = None;
        *rpc.tip.lock().unwrap() = genesis + 699;
        rpc.ranges.lock().unwrap().clear();

        let st_retry = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_retry.state, "reading");
        assert_eq!(st_retry.progress.next_block, genesis + 100);

        let deadline2 = Instant::now() + Duration::from_secs(15);
        let st_done = loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if st.state != "reading" {
                break st;
            }
            assert!(Instant::now() < deadline2, "timed out waiting for worker retry");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_done.state, "done");
        assert_eq!(st_done.progress.next_block, genesis + 700);
        // Never re-read earlier than next_block - HEAD_REREAD_BLOCKS.
        let ranges = rpc.ranges.lock().unwrap().clone();
        assert!(
            ranges.iter().all(|(a, _)| *a >= genesis + 100 - HEAD_REREAD_BLOCKS),
            "re-read old blocks: {ranges:?}"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn two_starts_do_not_make_two_workers() {
        use std::sync::Condvar;

        struct GatedLez {
            inner: MockLez,
            gate: (Mutex<bool>, Condvar),
        }
        impl LezRpc for GatedLez {
            fn describe(&self) -> String {
                "gated-lez".into()
            }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                if method == "getBlockRange" {
                    let (m, cv) = &self.gate;
                    let mut paused = m.lock().unwrap();
                    while *paused {
                        paused = cv.wait(paused).unwrap();
                    }
                }
                self.inner.call(method, params)
            }
        }

        let d = v5_dep();
        let genesis = genesis_block(&d);
        let dir = tmp_dir("two-starts");
        let rpc = Arc::new(GatedLez {
            inner: MockLez::new(genesis + 550), // 551 unread blocks > 500
            gate: (Mutex::new(true), Condvar::new()),
        });

        // First start spawns the worker and returns reading immediately.
        let s1 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(s1.state, "reading");

        // Second status() AND sync_foreground() while worker is paused MUST return immediately
        // without blocking on the writer lock and without spawning a second worker!
        let s2 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(s2.state, "reading");
        let mut sync_state = SyncState::default();
        let fg = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, DEFAULT_BUDGET_MS, &mut sync_state).unwrap();
        assert!(matches!(fg, SyncOutcome::Reading(_)));

        // Unblock the gate and wait for the single worker to finish.
        {
            let (m, cv) = &rpc.gate;
            *m.lock().unwrap() = false;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if st.state == "done" {
                assert_eq!(st.progress.next_block, genesis + 551);
                break;
            }
            assert_ne!(st.state, "error", "unexpected worker error: {st:?}");
            assert!(Instant::now() < deadline, "timed out waiting for worker");
            std::thread::sleep(Duration::from_millis(25));
        }

        // Every range was requested EXACTLY ONCE (proving only one worker ran).
        let mut ranges = rpc.inner.ranges.lock().unwrap().clone();
        ranges.sort();
        let unique: BTreeSet<(u64, u64)> = ranges.iter().copied().collect();
        assert_eq!(ranges.len(), unique.len(), "duplicate range requests from two workers: {ranges:?}");
        assert_eq!(ranges.len(), 6);

        let _ = std::fs::remove_dir_all(dir);
    }

    fn v4_dep() -> Deployment {
        config::builtin("bridge-test-network-v4").unwrap()
    }

    /// Shared instrumentation across multiple fake deployments / foreground + background callers.
    struct SharedMetrics {
        in_flight: usize,
        max_in_flight: usize,
        starts: Vec<(Instant, String, u64, u64)>,
    }

    struct InstrumentedLez {
        tag: String,
        tip: Mutex<u64>,
        metrics: Arc<Mutex<SharedMetrics>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        call_delay: Duration,
        rate_limit_once: Mutex<Option<u64>>,
    }

    impl InstrumentedLez {
        fn new(
            tag: &str,
            tip: u64,
            metrics: Arc<Mutex<SharedMetrics>>,
            gate: Arc<(Mutex<bool>, Condvar)>,
            call_delay: Duration,
        ) -> Self {
            InstrumentedLez {
                tag: tag.to_owned(),
                tip: Mutex::new(tip),
                metrics,
                gate,
                call_delay,
                rate_limit_once: Mutex::new(None),
            }
        }
    }

    impl LezRpc for InstrumentedLez {
        fn describe(&self) -> String {
            format!("instrumented-{}", self.tag)
        }
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            match method {
                "getLastBlockId" => Ok(json!(*self.tip.lock().unwrap())),
                "getBlockRange" => {
                    let a = params[0].as_u64().unwrap();
                    let b = params[1].as_u64().unwrap();
                    assert!(b >= a && b - a < lez::MAX_RANGE);
                    {
                        let mut m = self.metrics.lock().unwrap();
                        m.in_flight += 1;
                        if m.in_flight > m.max_in_flight {
                            m.max_in_flight = m.in_flight;
                        }
                        m.starts.push((Instant::now(), self.tag.clone(), a, b));
                    }

                    // Ensure in_flight is decremented on every exit path.
                    struct InFlightGuard(Arc<Mutex<SharedMetrics>>);
                    impl Drop for InFlightGuard {
                        fn drop(&mut self) {
                            let mut m = self.0.lock().unwrap();
                            m.in_flight -= 1;
                        }
                    }
                    let _g = InFlightGuard(self.metrics.clone());

                    {
                        let (lock, cv) = &*self.gate;
                        let mut paused = lock.lock().unwrap();
                        while *paused {
                            paused = cv.wait(paused).unwrap();
                        }
                    }
                    if !self.call_delay.is_zero() {
                        std::thread::sleep(self.call_delay);
                    }
                    if let Some(secs) = self.rate_limit_once.lock().unwrap().take() {
                        let mut p = Problem::new("rate_limited", "slow down".to_owned());
                        p.retry_after = Some(secs);
                        return Err(p);
                    }
                    let arr: Vec<Value> = (a..=b).map(|_| json!([0xaa, 0xbb])).collect();
                    Ok(Value::Array(arr))
                }
                other => Err(Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    #[test]
    fn one_reader_across_two_deployments_preempts_saves_and_resumes() {
        let dep_a = v5_dep();
        let dep_b = v4_dep();
        let gen_a = genesis_block(&dep_a);
        let gen_b = genesis_block(&dep_b);
        let pda_a = lez::pda(&util::lez_account(&dep_a.bridge_program).unwrap(), &lez::CONFIG_SEED);
        let dir = tmp_dir("r8-two-deps");

        let metrics = Arc::new(Mutex::new(SharedMetrics {
            in_flight: 0,
            max_in_flight: 0,
            starts: Vec::new(),
        }));
        let gate_a = Arc::new((Mutex::new(true), Condvar::new()));
        let gate_b = Arc::new((Mutex::new(false), Condvar::new()));

        // A: 800 blocks (8 ranges > 500); B: 600 blocks (6 ranges > 500).
        let rpc_a = Arc::new(InstrumentedLez::new(
            "A",
            gen_a + 799,
            metrics.clone(),
            gate_a.clone(),
            Duration::from_millis(0),
        ));
        let rpc_b = Arc::new(InstrumentedLez::new(
            "B",
            gen_b + 599,
            metrics.clone(),
            gate_b.clone(),
            Duration::from_millis(0),
        ));

        // 1. Start A.
        let s_a0 = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
        assert_eq!(s_a0.state, "reading");

        // Wait until A has 1 call in flight (held at gate_a; scheduler starts gently at 1 in flight).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let a_calls = metrics.lock().unwrap().starts.iter().filter(|s| s.1 == "A").count();
            if a_calls >= 1 {
                break;
            }
            assert!(Instant::now() < deadline, "timed out waiting for A to dispatch 1 call");
            std::thread::sleep(Duration::from_millis(20));
        }

        // 2. Ask for B while A's worker is running (with 1 call in flight).
        let s_b0 = status(rpc_b.as_ref(), rpc_b.clone(), &dir, &dep_b).unwrap();
        assert_eq!(s_b0.state, "reading");

        // While A's in-flight call is still blocked at gate_a, B MUST NOT start any getBlockRange
        // call, and A MUST NOT dispatch a 2nd range.
        std::thread::sleep(Duration::from_millis(700));
        {
            let m = metrics.lock().unwrap();
            let b_calls = m.starts.iter().filter(|s| s.1 == "B").count();
            let a_calls = m.starts.iter().filter(|s| s.1 == "A").count();
            assert_eq!(b_calls, 0, "B started before A finished draining in-flight calls");
            assert_eq!(a_calls, 1, "A dispatched new calls after B preempted it: {a_calls}");
        }

        // 3. Release gate_a so A finishes its in-flight call, applies it in order, saves cache,
        //    and hands off to B.
        {
            let (lock, cv) = &*gate_a;
            *lock.lock().unwrap() = false;
            cv.notify_all();
        }

        // Wait for B to start its first getBlockRange call (proving A finished and handed off).
        let deadline2 = Instant::now() + Duration::from_secs(10);
        loop {
            let b_calls = metrics.lock().unwrap().starts.iter().filter(|s| s.1 == "B").count();
            if b_calls >= 1 {
                break;
            }
            assert!(Instant::now() < deadline2, "timed out waiting for B to start after A yielded");
            std::thread::sleep(Duration::from_millis(20));
        }

        // 4. Verify A's saved on-disk cache has the exact next_block (gen_a + 100) and A's next
        //    status reports state="reading" with waiting={reason:"other_bridge"}.
        let path_a = cache_path(&dir, &dep_a.name, &pda_a);
        let saved_a = BlockCache::load(&path_a, &dep_a.name, pda_a, gen_a);
        assert_eq!(saved_a.next_block, gen_a + 100);

        let s_a_waiting = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
        assert_eq!(s_a_waiting.state, "reading");
        assert_eq!(s_a_waiting.progress.next_block, gen_a + 100);
        assert_eq!(s_a_waiting.progress.waiting, Some(ScanWaiting::OtherBridge));
        assert_eq!(s_a_waiting.progress.calls, 1);
        assert_eq!(s_a_waiting.to_json()["progress"]["waiting"], json!({"reason": "other_bridge"}));

        // 5. Let B finish completely.
        let deadline3 = Instant::now() + Duration::from_secs(15);
        loop {
            let sb = status(rpc_b.as_ref(), rpc_b.clone(), &dir, &dep_b).unwrap();
            if sb.state == "done" {
                assert_eq!(sb.progress.next_block, gen_b + 600);
                assert_eq!(sb.progress.waiting, None);
                assert_eq!(sb.progress.calls, 6);
                break;
            }
            assert_ne!(sb.state, "error", "B failed: {sb:?}");
            assert!(Instant::now() < deadline3, "timed out waiting for B to finish");
            std::thread::sleep(Duration::from_millis(25));
        }

        // 6. Ask for A again: A resumes from gen_a + 100 (never re-reads 0..100) and finishes.
        let s_a_resume = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
        assert_eq!(s_a_resume.state, "reading");
        assert_eq!(s_a_resume.progress.next_block, gen_a + 100);
        assert_eq!(s_a_resume.progress.waiting, None);

        let deadline4 = Instant::now() + Duration::from_secs(15);
        loop {
            let sa = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
            if sa.state == "done" {
                assert_eq!(sa.progress.next_block, gen_a + 800);
                assert_eq!(sa.progress.waiting, None);
                assert_eq!(sa.progress.calls, 8); // 712 blocks (including 12 head re-read) => 8 ranges
                break;
            }
            assert_ne!(sa.state, "error", "A resume failed: {sa:?}");
            assert!(Instant::now() < deadline4, "timed out waiting for A to finish after resume");
            std::thread::sleep(Duration::from_millis(25));
        }

        // 7. Verify module-wide invariants across ALL starts from BOTH A and B:
        let m = metrics.lock().unwrap();
        assert!(m.max_in_flight <= MAX_IN_FLIGHT, "in_flight exceeded 3: {}", m.max_in_flight);
        assert_eq!(m.starts.len(), 15); // 1 (A phase 1) + 6 (B) + 8 (A resumed with 12-block head re-read)
        // A's phase 1 call (1), then all 6 B calls, then A's 8 resumed calls — never interleaved!
        let tags: Vec<&str> = m.starts.iter().map(|s| s.1.as_str()).collect();
        assert_eq!(tags, vec!["A", "B", "B", "B", "B", "B", "B", "A", "A", "A", "A", "A", "A", "A", "A"]);
        // A's resumed ranges all start at >= gen_a + 100 - HEAD_REREAD_BLOCKS.
        for s in &m.starts[7..] {
            assert!(s.2 >= gen_a + 100 - HEAD_REREAD_BLOCKS, "A re-read already-saved range: {:?}", s);
        }
        // Consecutive start times across both deployments respect 500 ms spacing.
        for w in m.starts.windows(2) {
            let gap_ms = w[1].0.saturating_duration_since(w[0].0).as_millis() as u64;
            assert!(
                gap_ms >= MIN_RANGE_INTERVAL_MS - 30,
                "starts too close across deployments: {}ms ({:?} -> {:?})",
                gap_ms,
                w[0].1,
                w[1].1
            );
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn foreground_top_up_shares_module_wide_pacer_with_worker() {
        let dep_a = v5_dep();
        let dep_b = v4_dep();
        let gen_a = genesis_block(&dep_a);
        let gen_b = genesis_block(&dep_b);
        let dir = tmp_dir("r8-fg-pacer");

        let metrics = Arc::new(Mutex::new(SharedMetrics {
            in_flight: 0,
            max_in_flight: 0,
            starts: Vec::new(),
        }));
        let open_gate = Arc::new((Mutex::new(false), Condvar::new()));

        // A's worker: 600 blocks (> 500), slow enough (800 ms per call) to hold up to 3 calls in flight.
        let rpc_a = Arc::new(InstrumentedLez::new(
            "worker-A",
            gen_a + 599,
            metrics.clone(),
            open_gate.clone(),
            Duration::from_millis(800),
        ));
        // B's foreground top-up: 200 blocks (<= 500 => foreground top-up), first call returns 429 Retry-After: 2.
        let rpc_b = Arc::new(InstrumentedLez::new(
            "fg-B",
            gen_b + 199,
            metrics.clone(),
            open_gate.clone(),
            Duration::from_millis(50),
        ));
        *rpc_b.rate_limit_once.lock().unwrap() = Some(2);

        // Start A's background worker.
        let sa = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
        assert_eq!(sa.state, "reading");

        // Wait until A has started at least 2 calls, then run foreground sync for B concurrently!
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if metrics.lock().unwrap().starts.len() >= 2 {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut fg_state = SyncState::default();
        let fg_out = sync_foreground(
            rpc_b.as_ref(),
            rpc_b.clone(),
            &dir,
            &dep_b,
            DEFAULT_BUDGET_MS,
            &mut fg_state,
        )
        .unwrap();
        match fg_out {
            SyncOutcome::Done(cache_b) => assert_eq!(cache_b.next_block, gen_b + 200),
            SyncOutcome::Reading(p) => panic!("expected foreground top-up to finish within 8s budget, got {p:?}"),
        }

        // Wait for A's worker to finish too.
        let deadline2 = Instant::now() + Duration::from_secs(20);
        loop {
            let st = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
            if st.state == "done" {
                assert_eq!(st.progress.next_block, gen_a + 600);
                break;
            }
            assert_ne!(st.state, "error", "{st:?}");
            assert!(Instant::now() < deadline2, "timed out waiting for worker-A");
            std::thread::sleep(Duration::from_millis(25));
        }

        let m = metrics.lock().unwrap();
        assert!(
            m.max_in_flight <= MAX_IN_FLIGHT,
            "worker + foreground exceeded MAX_IN_FLIGHT (3): {}",
            m.max_in_flight
        );
        // Must have both worker-A (6) and fg-B (3: 1 rate-limited + 2 ok) calls.
        assert_eq!(m.starts.iter().filter(|s| s.1 == "worker-A").count(), 6);
        assert_eq!(m.starts.iter().filter(|s| s.1 == "fg-B").count(), 3);

        // Every consecutive pair of starts across worker + foreground is >= 500 ms apart
        // (so total never passes 2 starts/second).
        for w in m.starts.windows(2) {
            let gap_ms = w[1].0.saturating_duration_since(w[0].0).as_millis() as u64;
            assert!(
                gap_ms >= MIN_RANGE_INTERVAL_MS - 30,
                "worker + foreground starts too close: {}ms ({:?} -> {:?})",
                gap_ms,
                w[0].1,
                w[1].1
            );
        }

        // After fg-B's first call returned 429 Retry-After: 2, the NEXT start (from EITHER worker-A
        // or fg-B!) must be at least ~2 seconds later (shared 429 pause).
        let first_fg_idx = m.starts.iter().position(|s| s.1 == "fg-B").unwrap();
        assert!(first_fg_idx + 1 < m.starts.len());
        let pause_gap_ms = m.starts[first_fg_idx + 1]
            .0
            .saturating_duration_since(m.starts[first_fg_idx].0)
            .as_millis() as u64;
        assert!(
            pause_gap_ms >= 1_900,
            "expected shared 2s 429 pause across worker and foreground, got {}ms",
            pause_gap_ms
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rate_limit_429_reports_waiting_seconds_then_resumes_reading() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let dir = tmp_dir("r8-429-status");

        let metrics = Arc::new(Mutex::new(SharedMetrics {
            in_flight: 0,
            max_in_flight: 0,
            starts: Vec::new(),
        }));
        let open_gate = Arc::new((Mutex::new(false), Condvar::new()));

        // 600 unread blocks (> 500); first getBlockRange answers 429 with Retry-After: 4.
        let rpc = Arc::new(InstrumentedLez::new(
            "rl",
            genesis + 599,
            metrics.clone(),
            open_gate,
            Duration::from_millis(0),
        ));
        *rpc.rate_limit_once.lock().unwrap() = Some(4);

        let s0 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(s0.state, "reading");

        let mut seen_rl_seconds: Vec<u64> = Vec::new();
        let mut saw_none_after_rl = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        let final_status = loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if let Some(ScanWaiting::RateLimited { seconds }) = st.progress.waiting {
                assert!(
                    (1..=4).contains(&seconds),
                    "expected rate_limited seconds in 1..=4, got {seconds}"
                );
                let j = st.to_json();
                assert_eq!(j["progress"]["waiting"], json!({"reason": "rate_limited", "seconds": seconds}));
                if seen_rl_seconds.last() != Some(&seconds) {
                    seen_rl_seconds.push(seconds);
                }
            } else if !seen_rl_seconds.is_empty() && st.state == "reading" && st.progress.waiting.is_none() {
                saw_none_after_rl = true;
            }
            if st.state == "done" {
                break st;
            }
            assert_ne!(st.state, "error", "unexpected error: {st:?}");
            assert!(Instant::now() < deadline, "timed out waiting for 429 pause and scan completion");
            std::thread::sleep(Duration::from_millis(100));
        };

        assert!(!seen_rl_seconds.is_empty(), "never observed waiting=rate_limited during 4s pause");
        assert!(
            seen_rl_seconds.len() >= 2,
            "expected countdown across seconds 1..=4, saw {seen_rl_seconds:?}"
        );
        assert!(saw_none_after_rl, "expected reading to resume with waiting=null after 429 pause");
        assert_eq!(final_status.state, "done");
        assert_eq!(final_status.progress.next_block, genesis + 600);
        assert_eq!(final_status.progress.waiting, None);
        assert_eq!(final_status.progress.calls, 7); // 1 rate-limited + 6 successful ranges
        assert_eq!(final_status.progress.retried, 1);

        let j = final_status.to_json();
        assert_eq!(j["progress"]["waiting"], Value::Null);
        assert_eq!(j["progress"]["calls"], 7);
        assert_eq!(j["progress"]["retried"], 1);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pacer_clamps_huge_and_zero_retry_after_without_panicking() {
        // Retry-After = u64::MAX must clamp to 60 s and never panic on Instant overflow.
        let pacer = BlockPacer::new();
        let permit = match pacer.try_acquire() {
            AcquireResult::Acquired(p) => p,
            _ => panic!("expected immediate acquire"),
        };
        let mut huge = Problem::new("rate_limited", "slow down".to_owned());
        huge.retry_after = Some(u64::MAX);
        permit.note_rate_limited(huge.retry_after);

        let left = pacer.rate_limit_seconds_left().expect("expected active rate-limit pause");
        assert!((1..=60).contains(&left), "expected clamped pause in 1..=60 s, got {left}");
        match pacer.try_acquire() {
            AcquireResult::Wait(dur) => {
                assert!(dur <= Duration::from_secs(60), "pause exceeded 60 s: {dur:?}");
                assert!(dur >= Duration::from_secs(55), "pause unexpectedly short: {dur:?}");
            }
            _ => panic!("expected Wait after 429"),
        }

        // Retry-After = 0 clamps up to 1 s.
        let pacer_zero = BlockPacer::new();
        let permit_zero = match pacer_zero.try_acquire() {
            AcquireResult::Acquired(p) => p,
            _ => panic!("expected immediate acquire"),
        };
        let mut zero = Problem::new("rate_limited", "slow down".to_owned());
        zero.retry_after = Some(0);
        permit_zero.note_rate_limited(zero.retry_after);

        let left_zero = pacer_zero.rate_limit_seconds_left().expect("expected 1 s pause");
        assert_eq!(left_zero, 1);
        match pacer_zero.try_acquire() {
            AcquireResult::Wait(dur) => {
                assert!(dur <= Duration::from_secs(1), "0 Retry-After should clamp to 1 s: {dur:?}");
            }
            _ => panic!("expected Wait after 0 Retry-After"),
        }
    }

    #[test]
    fn helper_panic_retries_once_then_ends_cleanly_and_second_deployment_still_runs() {
        struct PanickingLez {
            tip: u64,
            panic_range_start: u64,
            max_panics: usize,
            panic_count: AtomicUsize,
        }
        impl LezRpc for PanickingLez {
            fn describe(&self) -> String {
                "panicking-lez".into()
            }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                match method {
                    "getLastBlockId" => Ok(json!(self.tip)),
                    "getBlockRange" => {
                        let a = params[0].as_u64().unwrap();
                        let b = params[1].as_u64().unwrap();
                        if a == self.panic_range_start {
                            let prev = self.panic_count.fetch_add(1, Ordering::SeqCst);
                            if prev < self.max_panics {
                                panic!("simulated helper panic on range {a}..={b}");
                            }
                        }
                        let arr: Vec<Value> = (a..=b).map(|_| json!([0xaa, 0xbb])).collect();
                        Ok(Value::Array(arr))
                    }
                    other => Err(Problem::new("refused", format!("unexpected {other}"))),
                }
            }
        }

        let dep_a = v5_dep();
        let dep_b = v4_dep();
        let gen_a = genesis_block(&dep_a);
        let gen_b = genesis_block(&dep_b);

        // Part A: mock panics ONLY ONCE on range 2 -> retried once and succeeds.
        let dir_once = tmp_dir("r9-panic-once");
        let rpc_once = Arc::new(PanickingLez {
            tip: gen_a + 599,
            panic_range_start: gen_a + 100,
            max_panics: 1,
            panic_count: AtomicUsize::new(0),
        });
        let s0 = status(rpc_once.as_ref(), rpc_once.clone(), &dir_once, &dep_a).unwrap();
        assert_eq!(s0.state, "reading");
        let deadline = Instant::now() + Duration::from_secs(30);
        let st_once = loop {
            let st = status(rpc_once.as_ref(), rpc_once.clone(), &dir_once, &dep_a).unwrap();
            if st.state != "reading" {
                break st;
            }
            assert!(Instant::now() < deadline, "timed out waiting for single-panic retry");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_once.state, "done", "single panic should retry and succeed: {st_once:?}");
        assert_eq!(st_once.progress.next_block, gen_a + 600);
        assert_eq!(st_once.progress.retried, 1);
        assert_eq!(rpc_once.panic_count.load(Ordering::SeqCst), 2);
        let reader_once = reader_for(&dir_once);
        let t_deadline = Instant::now() + Duration::from_secs(5);
        while reader_once.control.lock().unwrap().thread_running {
            assert!(Instant::now() < t_deadline, "thread_running stayed true after single-panic retry");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(dir_once);

        // Part B: mock ALWAYS panics on range 2 -> retries once, second panic ends run with plain
        // error, thread_running goes false, status stops saying "reading", and dep_b still runs.
        let dir_twice = tmp_dir("r9-panic-twice");
        let rpc_twice = Arc::new(PanickingLez {
            tip: gen_a + 599,
            panic_range_start: gen_a + 100,
            max_panics: usize::MAX,
            panic_count: AtomicUsize::new(0),
        });
        let s1 = status(rpc_twice.as_ref(), rpc_twice.clone(), &dir_twice, &dep_a).unwrap();
        assert_eq!(s1.state, "reading");
        let deadline2 = Instant::now() + Duration::from_secs(30);
        let st_err = loop {
            let st = status(rpc_twice.as_ref(), rpc_twice.clone(), &dir_twice, &dep_a).unwrap();
            if st.state != "reading" {
                break st;
            }
            assert!(Instant::now() < deadline2, "reader hung after repeated helper panic");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_err.state, "error", "expected plain error after second panic: {st_err:?}");
        assert!(st_err.error.as_deref().unwrap_or("").contains("internal error"), "{st_err:?}");
        assert_eq!(st_err.progress.next_block, gen_a + 100);
        assert_eq!(rpc_twice.panic_count.load(Ordering::SeqCst), 2, "must retry once then stop on second panic");

        let reader_twice = reader_for(&dir_twice);
        let t_deadline2 = Instant::now() + Duration::from_secs(5);
        while reader_twice.control.lock().unwrap().thread_running {
            assert!(Instant::now() < t_deadline2, "thread_running stayed true after helper panic");
            std::thread::sleep(Duration::from_millis(10));
        }

        // Second deployment's read still runs cleanly on the same module reader afterwards.
        let rpc_b = Arc::new(MockLez::new(gen_b + 599));
        let sb0 = status(rpc_b.as_ref(), rpc_b.clone(), &dir_twice, &dep_b).unwrap();
        assert_eq!(sb0.state, "reading");
        let deadline3 = Instant::now() + Duration::from_secs(30);
        let sb_done = loop {
            let st = status(rpc_b.as_ref(), rpc_b.clone(), &dir_twice, &dep_b).unwrap();
            if st.state != "reading" {
                break st;
            }
            assert!(Instant::now() < deadline3, "second deployment timed out after prior helper panic");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(sb_done.state, "done", "{sb_done:?}");
        assert_eq!(sb_done.progress.next_block, gen_b + 600);
        let t_deadline3 = Instant::now() + Duration::from_secs(5);
        while reader_twice.control.lock().unwrap().thread_running {
            assert!(Instant::now() < t_deadline3, "thread_running stayed true after second deployment");
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(dir_twice);
    }

    #[test]
    fn send_back_scans_and_background_reader_share_module_wide_pacer() {
        let dep_a = v5_dep();
        let gen_a = genesis_block(&dep_a);
        let dir = tmp_dir("r9-scan-pacer");

        let metrics = Arc::new(Mutex::new(SharedMetrics {
            in_flight: 0,
            max_in_flight: 0,
            starts: Vec::new(),
        }));
        let open_gate = Arc::new((Mutex::new(false), Condvar::new()));

        let rpc_bg = Arc::new(InstrumentedLez::new(
            "bg",
            gen_a + 599, // 6 ranges
            metrics.clone(),
            open_gate.clone(),
            Duration::from_millis(100),
        ));
        let rpc_scan1 = Arc::new(InstrumentedLez::new(
            "scan-1",
            300,
            metrics.clone(),
            open_gate.clone(),
            Duration::from_millis(100),
        ));
        let rpc_scan2 = Arc::new(InstrumentedLez::new(
            "scan-2",
            300,
            metrics.clone(),
            open_gate.clone(),
            Duration::from_millis(100),
        ));
        // Trigger a shared 2 s 429 pause from scan-2 so we also verify 429 pauses all three.
        *rpc_scan2.rate_limit_once.lock().unwrap() = Some(2);

        // Start the background reader first.
        let s0 = status(rpc_bg.as_ref(), rpc_bg.clone(), &dir, &dep_a).unwrap();
        assert_eq!(s0.state, "reading");

        // Wait until the background reader has started at least 1 call, then launch two send-back scans.
        let wait_bg = Instant::now() + Duration::from_secs(10);
        while metrics.lock().unwrap().starts.is_empty() {
            assert!(Instant::now() < wait_bg, "bg reader never started");
            std::thread::sleep(Duration::from_millis(10));
        }

        let dir1 = dir.clone();
        let s1_rpc = rpc_scan1.clone();
        let t1 = std::thread::spawn(move || {
            let needle = [0xeeu8; 32];
            lez::scan_blocks(s1_rpc.as_ref(), &dir1, &needle, 1, 300, lez::MAX_RANGE)
        });
        let dir2 = dir.clone();
        let s2_rpc = rpc_scan2.clone();
        let t2 = std::thread::spawn(move || {
            let needle = [0xffu8; 32];
            lez::scan_blocks(s2_rpc.as_ref(), &dir2, &needle, 1, 300, lez::MAX_RANGE)
        });

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert_eq!((r1.found, r1.last, r1.problem), (None, 300, None));
        assert_eq!((r2.found, r2.last, r2.problem), (None, 300, None));

        // Wait for the background reader to finish too.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let st = status(rpc_bg.as_ref(), rpc_bg.clone(), &dir, &dep_a).unwrap();
            if st.state == "done" {
                assert_eq!(st.progress.next_block, gen_a + 600);
                break;
            }
            assert_ne!(st.state, "error", "{st:?}");
            assert!(Instant::now() < deadline, "timed out waiting for bg reader");
            std::thread::sleep(Duration::from_millis(25));
        }

        let m = metrics.lock().unwrap();
        assert!(
            m.max_in_flight <= MAX_IN_FLIGHT,
            "bg + 2 scans exceeded MAX_IN_FLIGHT (3): {}",
            m.max_in_flight
        );
        assert_eq!(m.starts.iter().filter(|s| s.1 == "bg").count(), 6);
        assert_eq!(m.starts.iter().filter(|s| s.1 == "scan-1").count(), 3);
        assert_eq!(m.starts.iter().filter(|s| s.1 == "scan-2").count(), 4);

        // No two getBlockRange starts across bg + scan-1 + scan-2 are closer than 500 ms.
        for w in m.starts.windows(2) {
            let gap_ms = w[1].0.saturating_duration_since(w[0].0).as_millis() as u64;
            assert!(
                gap_ms >= MIN_RANGE_INTERVAL_MS - 30,
                "bg + scans starts too close: {}ms ({:?} -> {:?})",
                gap_ms,
                w[0].1,
                w[1].1
            );
        }

        // After scan-2's first call returned 429 (Retry-After: 2), the next start across ANY
        // caller must be delayed by the shared 2 s pause.
        let first_s2_idx = m.starts.iter().position(|s| s.1 == "scan-2").unwrap();
        assert!(first_s2_idx + 1 < m.starts.len());
        let pause_gap_ms = m.starts[first_s2_idx + 1]
            .0
            .saturating_duration_since(m.starts[first_s2_idx].0)
            .as_millis() as u64;
        assert!(
            pause_gap_ms >= 1_900,
            "expected shared 2s 429 pause across bg and scans, got {}ms",
            pause_gap_ms
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retried_counts_only_ranges_actually_retried() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let empty = HashMap::new();

        // 1. 429 arriving while yielding is NOT retried and must not increment `retried`.
        let base1 = genesis + 300;
        let mut cache1 = BlockCache::empty(&d.name, pda, genesis);
        let mut sched1 = WorkerScheduler::new(genesis, base1 + 399, pda, 0);
        let mut starts1 = Vec::new();
        let t1 = warm_up_scheduler(&mut sched1, &mut cache1, 3, 0, &mut starts1);
        assert_eq!(sched1.max_in_flight(t1), 2);
        assert_eq!(sched1.next_action(&cache1, t1), WorkerAction::Dispatch(base1, base1 + 99));
        assert_eq!(sched1.next_action(&cache1, t1 + 500), WorkerAction::Dispatch(base1 + 100, base1 + 199));
        sched1.request_yield();
        sched1.on_response(
            base1,
            base1 + 99,
            Err(Problem::new("rate_limited", "slow down".to_owned())),
            &mut cache1,
            t1 + 600,
        );
        sched1.on_response(
            base1 + 100,
            base1 + 199,
            Ok(ok_range_value(base1 + 100, base1 + 199, &empty)),
            &mut cache1,
            t1 + 700,
        );
        assert_eq!(sched1.retried(), 0, "429 while yielding must not increment retried");
        assert_eq!(sched1.next_work_step(&cache1, t1 + 700), WorkStep::Yielded);

        // 2. 429 arriving while stopping is NOT retried and must not increment `retried`.
        let base2 = genesis + 300;
        let mut cache2 = BlockCache::empty(&d.name, pda, genesis);
        let mut sched2 = WorkerScheduler::new(genesis, base2 + 399, pda, 0);
        let mut starts2 = Vec::new();
        let t2 = warm_up_scheduler(&mut sched2, &mut cache2, 3, 0, &mut starts2);
        assert_eq!(sched2.max_in_flight(t2), 2);
        assert_eq!(sched2.next_action(&cache2, t2), WorkerAction::Dispatch(base2, base2 + 99));
        assert_eq!(sched2.next_action(&cache2, t2 + 500), WorkerAction::Dispatch(base2 + 100, base2 + 199));
        sched2.on_response(
            base2 + 100,
            base2 + 199,
            Err(Problem::new("unreachable", "fatal".to_owned())),
            &mut cache2,
            t2 + 600,
        );
        sched2.on_response(
            base2,
            base2 + 99,
            Err(Problem::new("rate_limited", "slow down".to_owned())),
            &mut cache2,
            t2 + 700,
        );
        assert_eq!(sched2.retried(), 0, "429 while stopping must not increment retried");
        assert_eq!(sched2.next_action(&cache2, t2 + 700), WorkerAction::Failed("fatal".to_owned()));

        // 3. Normal 429 (neither yielding nor stopping) IS retried and increments `retried` to 1.
        let mut cache3 = BlockCache::empty(&d.name, pda, genesis);
        let mut sched3 = WorkerScheduler::new(genesis, genesis + 199, pda, 0);
        assert_eq!(sched3.next_action(&cache3, 0), WorkerAction::Dispatch(genesis, genesis + 99));
        let mut p429 = Problem::new("rate_limited", "slow down".to_owned());
        p429.retry_after = Some(2);
        sched3.on_response(genesis, genesis + 99, Err(p429), &mut cache3, 100);
        assert_eq!(sched3.retried(), 1);
        assert_eq!(sched3.next_action(&cache3, 2_100), WorkerAction::Dispatch(genesis, genesis + 99));
    }

    #[test]
    fn enqueue_worker_does_not_drop_request_between_status_update_and_active_clear() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r9-enqueue-race");
        let path = cache_path(&dir, &d.name, &pda);

        let reader = reader_for(&dir);
        let slot = reader.get_slot(&path);

        // Simulate the exact window where a previous run already updated `slot.status.running` to
        // false, while `ctrl.active` still names `path` and `ctrl.pending` is None.
        {
            let mut ctrl = reader.control.lock().unwrap();
            ctrl.active = Some(path.clone());
            ctrl.active_slot = Some(slot.clone());
            ctrl.pending = None;
            ctrl.thread_running = false;
            let mut snap = slot.status.lock().unwrap();
            snap.running = false;
        }

        let rpc = Arc::new(MockLez::new(genesis + 599));
        reader.enqueue_worker(
            WorkerRequest {
                slot: slot.clone(),
                path: path.clone(),
                deployment: d.name.clone(),
                config_pda: pda,
                genesis,
                target_block: genesis + 599,
                finalized: None,
                raw_rpc: rpc.clone(),
                reset_note: None,
            },
            genesis,
        );

        // Request must NOT have been dropped: the worker must run to completion.
        let deadline = Instant::now() + Duration::from_secs(30);
        let st_done = loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if st.state == "done" {
                break st;
            }
            assert_ne!(st.state, "error", "{st:?}");
            assert!(Instant::now() < deadline, "enqueue_worker dropped the request");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_done.progress.next_block, genesis + 600);

        // Once finished, `ctrl.active` is cleared atomically with `snap.running == false`.
        let ctrl = reader.control.lock().unwrap();
        assert!(ctrl.active.is_none(), "ctrl.active stayed set after run ended");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Stand-in LEZ RPC that returns scripted errors for specific `getBlockRange` starts before
    /// answering normally, used to test transient retries and real failures without network I/O.
    struct ScriptedRangeLez {
        tip: u64,
        blocks: HashMap<u64, Vec<u8>>,
        errors_by_start: Mutex<HashMap<u64, std::collections::VecDeque<Problem>>>,
        calls: Mutex<Vec<(u64, u64)>>,
    }

    impl ScriptedRangeLez {
        fn new(tip: u64) -> Self {
            ScriptedRangeLez {
                tip,
                blocks: HashMap::new(),
                errors_by_start: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn script_errors(&self, range_start: u64, problems: Vec<Problem>) {
            self.errors_by_start
                .lock()
                .unwrap()
                .entry(range_start)
                .or_default()
                .extend(problems);
        }
    }

    impl LezRpc for ScriptedRangeLez {
        fn describe(&self) -> String {
            "https://lez.nameswallet.app/".into()
        }

        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            match method {
                "getLastBlockId" => Ok(json!(self.tip)),
                "getBlockRange" => {
                    let a = params[0].as_u64().unwrap();
                    let b = params[1].as_u64().unwrap();
                    assert!(b >= a && b - a < lez::MAX_RANGE);
                    self.calls.lock().unwrap().push((a, b));
                    if let Some(prob) = self
                        .errors_by_start
                        .lock()
                        .unwrap()
                        .get_mut(&a)
                        .and_then(|q| q.pop_front())
                    {
                        return Err(prob);
                    }
                    Ok(ok_range_value(a, b, &self.blocks))
                }
                other => Err(Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    /// Drives `WorkerScheduler` synchronously against `rpc` using `wallet::clock` so retry waits
    /// take zero real time, recording every retry-wait `BlockCacheStatus` snapshot along the way.
    fn drive_scheduler_stand_in(
        rpc: &dyn LezRpc,
        cache: &mut BlockCache,
        sched: &mut WorkerScheduler,
    ) -> (BlockCacheStatus, Vec<(u64, BlockCacheStatus)>) {
        let mut retry_waits = Vec::new();
        loop {
            let now = wallet::clock::now_ms();
            match sched.next_action(cache, now) {
                WorkerAction::Dispatch(a, b) => {
                    assert!(
                        sched.in_flight_count() <= sched.max_in_flight(now),
                        "in_flight {} exceeded cap {} at t={now}",
                        sched.in_flight_count(),
                        sched.max_in_flight(now)
                    );
                    let res = rpc.call("getBlockRange", json!([a, b]));
                    sched.on_response(a, b, res, cache, wallet::clock::now_ms());
                }
                WorkerAction::Wait(ms) => {
                    let st = sched.status_at(cache, now);
                    if matches!(st.progress.waiting, Some(ScanWaiting::Retrying { .. })) {
                        retry_waits.push((ms, st));
                    }
                    wallet::clock::sleep_ms(ms);
                }
                WorkerAction::Save => {
                    sched.mark_saved(now);
                }
                WorkerAction::Done | WorkerAction::Failed(_) => {
                    return (sched.status_at(cache, wallet::clock::now_ms()), retry_waits);
                }
                WorkerAction::WaitResult => {
                    panic!("unexpected WaitResult with {} in flight", sched.in_flight_count());
                }
            }
        }
    }

    #[test]
    fn transient_two_timeouts_retry_and_finish_with_every_block() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 399; // 4 ranges of 100 blocks

        let e1 = [0x41u8; 32];
        let e2 = [0x42u8; 32];
        let mut rpc = ScriptedRangeLez::new(tip);
        let mut b1 = vec![0x01; 4];
        b1.extend_from_slice(&pda);
        b1.extend_from_slice(&e1);
        rpc.blocks.insert(genesis + 142, b1);
        let mut b2 = vec![0x02; 4];
        b2.extend_from_slice(&pda);
        b2.extend_from_slice(&e2);
        rpc.blocks.insert(genesis + 350, b2);

        let timeout_err = || lez::http_transport_problem("https://lez.nameswallet.app/", "timed out reading response");
        rpc.script_errors(genesis + 100, vec![timeout_err(), timeout_err()]);

        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let (final_st, retry_waits) = drive_scheduler_stand_in(&rpc, &mut cache, &mut sched);

        assert_eq!(final_st.state, "done");
        assert_eq!(final_st.error, None);
        assert_eq!(final_st.to_json()["error"], Value::Null);
        assert_eq!(final_st.progress.retried, 2);
        assert_eq!(final_st.progress.next_block, tip + 1);
        assert_eq!(cache.next_block, tip + 1);
        assert_eq!(cache.find_commitment(&e1), Some(genesis + 142));
        assert_eq!(cache.find_commitment(&e2), Some(genesis + 350));

        // First retry waited 2 s, second retry waited 5 s, both reporting reading + plain note.
        assert_eq!(retry_waits.len(), 2, "expected 2 retry waits, got {retry_waits:?}");
        assert_eq!(retry_waits[0].0, 2_000);
        assert_eq!(retry_waits[0].1.state, "reading");
        assert_eq!(retry_waits[0].1.error, None);
        assert_eq!(retry_waits[0].1.progress.waiting, Some(ScanWaiting::Retrying { seconds: 2 }));
        assert_eq!(
            retry_waits[0].1.to_json()["note"],
            "The Logos endpoint is slow; trying again in 2 s"
        );

        assert_eq!(retry_waits[1].0, 5_000);
        assert_eq!(retry_waits[1].1.state, "reading");
        assert_eq!(retry_waits[1].1.error, None);
        assert_eq!(retry_waits[1].1.progress.waiting, Some(ScanWaiting::Retrying { seconds: 5 }));
        assert_eq!(
            retry_waits[1].1.to_json()["note"],
            "The Logos endpoint is slow; trying again in 5 s"
        );
    }

    #[test]
    fn transient_four_timeouts_end_with_todays_error_text() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 399;

        let rpc = ScriptedRangeLez::new(tip);
        let timeout_err = || lez::http_transport_problem("https://lez.nameswallet.app/", "timed out reading response");
        rpc.script_errors(
            genesis + 100,
            vec![timeout_err(), timeout_err(), timeout_err(), timeout_err()],
        );

        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let (final_st, retry_waits) = drive_scheduler_stand_in(&rpc, &mut cache, &mut sched);

        // Retried 3 times with 2 s, 5 s, 10 s backoffs before the 4th failure ended the read.
        let wait_ms: Vec<u64> = retry_waits.iter().map(|(ms, _)| *ms).collect();
        assert_eq!(wait_ms, vec![2_000, 5_000, 10_000]);
        assert_eq!(
            retry_waits[2].1.to_json()["note"],
            "The Logos endpoint is slow; trying again in 10 s"
        );
        assert_eq!(final_st.state, "error");
        assert_eq!(final_st.progress.retried, 3);
        assert_eq!(
            final_st.error.as_deref(),
            Some("could not reach https://lez.nameswallet.app/ (timed out reading response)")
        );
        // Unbroken run before the failing range was preserved.
        assert_eq!(cache.next_block, genesis + 100);
        assert_eq!(final_st.progress.next_block, genesis + 100);
    }

    #[test]
    fn http_400_fails_immediately_without_retry_and_502_503_504_retry() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 299;

        // HTTP 400 once: real failure at once, 0 retries, no retry wait.
        let rpc400 = ScriptedRangeLez::new(tip);
        rpc400.script_errors(
            genesis + 100,
            vec![lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 400, None, "")],
        );
        let mut cache400 = BlockCache::empty(&d.name, pda, genesis);
        let mut sched400 = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let (st400, waits400) = drive_scheduler_stand_in(&rpc400, &mut cache400, &mut sched400);
        assert_eq!(st400.state, "error");
        assert_eq!(st400.progress.retried, 0);
        assert!(waits400.is_empty(), "HTTP 400 must not enter retry wait: {waits400:?}");
        assert_eq!(
            st400.error.as_deref(),
            Some("https://lez.nameswallet.app/ answered HTTP 400 to getBlockRange")
        );
        assert_eq!(cache400.next_block, genesis + 100);

        // HTTP 502, 503, 504 on one range are transient and recover on attempt 4.
        wallet::stand_in::reset();
        let rpc5xx = ScriptedRangeLez::new(tip);
        rpc5xx.script_errors(
            genesis + 100,
            vec![
                lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 502, None, ""),
                lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 503, None, ""),
                lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 504, None, ""),
            ],
        );
        let mut cache5xx = BlockCache::empty(&d.name, pda, genesis);
        let mut sched5xx = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let (st5xx, waits5xx) = drive_scheduler_stand_in(&rpc5xx, &mut cache5xx, &mut sched5xx);
        assert_eq!(st5xx.state, "done");
        assert_eq!(st5xx.error, None);
        assert_eq!(st5xx.progress.retried, 3);
        assert_eq!(cache5xx.next_block, tip + 1);
        let wait_ms: Vec<u64> = waits5xx.iter().map(|(ms, _)| *ms).collect();
        assert_eq!(wait_ms, vec![2_000, 5_000, 10_000]);
    }

    #[test]
    fn transient_failure_caps_in_flight_to_one_for_60s_and_success_resets_range_count() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 1_999; // enough blocks for warm-up, failure, 60 s cap, and re-ramp
        let empty = HashMap::new();

        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let mut warm_starts = Vec::new();
        let after_warm = warm_up_scheduler(&mut sched, &mut cache, 6, wallet::clock::now_ms(), &mut warm_starts);
        wallet::stand_in::advance_ms(after_warm - wallet::clock::now_ms());
        let base = genesis + 600;
        assert_eq!(sched.max_in_flight(wallet::clock::now_ms()), MAX_IN_FLIGHT);

        // Now up to 3 ranges in flight, spaced 500 ms apart.
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base, base + 99));
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 100, base + 199));
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 200, base + 299));
        assert_eq!(sched.in_flight_count(), 3);

        // Range 2 fails transiently: single-flight cap holds for 60 s AND range_size halves to 50.
        let fail_t = wallet::clock::now_ms();
        let timeout_err = lez::http_transport_problem("https://lez.nameswallet.app/", "timed out reading response");
        sched.on_response(base + 100, base + 199, Err(timeout_err), &mut cache, fail_t);
        assert_eq!(sched.max_in_flight(fail_t), 1);
        assert_eq!(sched.range_size(), 50);
        assert_eq!(sched.retried(), 1);
        assert_eq!(sched.in_flight_count(), 2);

        // Even as ranges 1 and 3 are still in flight (or 1 remains in flight), no new range starts.
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::WaitResult);
        sched.on_response(base, base + 99, Ok(ok_range_value(base, base + 99, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(sched.in_flight_count(), 1);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::WaitResult);

        // Once range 3 finishes at fail_t + 500, scheduler waits remaining 1_500 ms until fail_t + 2_000.
        sched.on_response(base + 200, base + 299, Ok(ok_range_value(base + 200, base + 299, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(sched.in_flight_count(), 0);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Wait(1_500));

        // At fail_t + 2_000, first 50-block piece of range 2 retries; while in flight, no other range may start.
        wallet::stand_in::advance_ms(1_500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 100, base + 149));
        assert_eq!(sched.in_flight_count(), 1);
        wallet::stand_in::advance_ms(500);
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::WaitResult);

        // First piece succeeds -> its transient failure count is reset!
        sched.on_response(base + 100, base + 149, Ok(ok_range_value(base + 100, base + 149, &empty)), &mut cache, wallet::clock::now_ms());
        assert!(sched.transient_failures.is_empty(), "succeeded range must reset its own count");

        // Second 50-block piece finishes range 2 and drains range 3 as well.
        assert_eq!(sched.next_action(&cache, wallet::clock::now_ms()), WorkerAction::Dispatch(base + 150, base + 199));
        wallet::stand_in::advance_ms(500);
        sched.on_response(base + 150, base + 199, Ok(ok_range_value(base + 150, base + 199, &empty)), &mut cache, wallet::clock::now_ms());
        assert_eq!(cache.next_block, base + 300);

        // Still capped at 1 in flight at fail_t + 59_999 (even though replies during the 60 s were fast!).
        let before_expiry = fail_t + TRANSIENT_SINGLE_FLIGHT_MS - 1;
        wallet::stand_in::advance_ms(before_expiry - wallet::clock::now_ms());
        assert_eq!(sched.max_in_flight(wallet::clock::now_ms()), 1);

        // Once 60 s pass (fail_t + 60_000), concurrency starts back at 1 and ramps 1 -> 2 -> 3 on
        // 3 fast replies per step.
        wallet::stand_in::advance_ms(1);
        assert_eq!(sched.max_in_flight(wallet::clock::now_ms()), 1);
        let mut ramp_starts = Vec::new();
        let after_3 = warm_up_scheduler(&mut sched, &mut cache, 3, wallet::clock::now_ms(), &mut ramp_starts);
        wallet::stand_in::advance_ms(after_3 - wallet::clock::now_ms());
        assert_eq!(sched.max_in_flight(wallet::clock::now_ms()), 2);
        let after_6 = warm_up_scheduler(&mut sched, &mut cache, 3, wallet::clock::now_ms(), &mut ramp_starts);
        wallet::stand_in::advance_ms(after_6 - wallet::clock::now_ms());
        assert_eq!(sched.max_in_flight(wallet::clock::now_ms()), MAX_IN_FLIGHT);
    }

    #[test]
    fn live_worker_reports_retrying_status_note_then_finishes_done() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let dir = tmp_dir("r15-live-retrying");

        // 600 unread blocks (> 500 => background worker); first attempt on range 1 times out once.
        let rpc = Arc::new(ScriptedRangeLez::new(genesis + 599));
        rpc.script_errors(
            genesis,
            vec![lez::http_transport_problem("https://lez.nameswallet.app/", "timed out reading response")],
        );

        let s0 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(s0.state, "reading");

        let mut saw_retry_note = false;
        let deadline = Instant::now() + Duration::from_secs(20);
        let final_st = loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if let Some(ScanWaiting::Retrying { seconds }) = st.progress.waiting {
                assert!((1..=2).contains(&seconds), "expected 1..=2 s retry countdown, got {seconds}");
                assert_eq!(st.state, "reading");
                assert_eq!(st.error, None);
                let j = st.to_json();
                assert_eq!(j["note"], format!("The Logos endpoint is slow; trying again in {seconds} s"));
                assert_eq!(j["progress"]["waiting"]["reason"], "retrying");
                saw_retry_note = true;
            }
            if st.state == "done" {
                break st;
            }
            assert_ne!(st.state, "error", "transient timeout must not end in error: {st:?}");
            assert!(Instant::now() < deadline, "timed out waiting for transient retry to finish");
            std::thread::sleep(Duration::from_millis(50));
        };

        assert!(saw_retry_note, "never observed waiting=retrying note during 2 s backoff");
        assert_eq!(final_st.state, "done");
        assert_eq!(final_st.error, None);
        assert_eq!(final_st.progress.next_block, genesis + 600);
        assert_eq!(final_st.progress.retried, 1);
        assert_eq!(final_st.to_json()["note"], Value::Null);

        let _ = std::fs::remove_dir_all(dir);
    }

    struct SimReport {
        status: BlockCacheStatus,
        asked: Vec<(u64, u64)>,
        max_in_flight_observed: usize,
        max_allowed_observed: usize,
        allowed_after_replies: Vec<usize>,
    }

    /// Event-driven stand-in-clock simulator for `WorkerScheduler`: each dispatched range takes
    /// the latency returned by `responder(a, b)` in simulated milliseconds (zero real time).
    fn simulate_scheduler_stand_in<F>(
        cache: &mut BlockCache,
        sched: &mut WorkerScheduler,
        mut responder: F,
    ) -> SimReport
    where
        F: FnMut(u64, u64) -> (u64, Result<Value, Problem>),
    {
        let mut pending: Vec<(u64, u64, u64, Result<Value, Problem>)> = Vec::new();
        let mut asked = Vec::new();
        let mut max_in_flight_observed = 0usize;
        let mut max_allowed_observed = sched.max_in_flight(wallet::clock::now_ms());
        let mut allowed_after_replies = Vec::new();

        loop {
            let now = wallet::clock::now_ms();
            // Deliver every completed response due at or before `now` in completion order.
            loop {
                let next_due = pending
                    .iter()
                    .enumerate()
                    .filter(|(_, (done_at, _, _, _))| *done_at <= now)
                    .min_by_key(|(_, (done_at, a, _, _))| (*done_at, *a))
                    .map(|(i, _)| i);
                let Some(idx) = next_due else { break };
                let (_, a, b, res) = pending.remove(idx);
                let was_ok = res.is_ok();
                sched.on_response(a, b, res, cache, now);
                let allowed = sched.max_in_flight(now);
                max_allowed_observed = max_allowed_observed.max(allowed);
                if was_ok {
                    allowed_after_replies.push(allowed);
                }
            }

            let allowed = sched.max_in_flight(now);
            max_allowed_observed = max_allowed_observed.max(allowed);
            match sched.next_action(cache, now) {
                WorkerAction::Dispatch(a, b) => {
                    assert!(
                        sched.in_flight_count() <= sched.max_in_flight(now),
                        "in_flight {} exceeded cap {} at t={now}",
                        sched.in_flight_count(),
                        sched.max_in_flight(now)
                    );
                    max_in_flight_observed = max_in_flight_observed.max(sched.in_flight_count());
                    asked.push((a, b));
                    let (latency_ms, res) = responder(a, b);
                    pending.push((now.saturating_add(latency_ms), a, b, res));
                }
                WorkerAction::Wait(ms) => {
                    let target = now.saturating_add(ms);
                    let earliest_done = pending.iter().map(|(d, _, _, _)| *d).min();
                    let next_t = earliest_done.map_or(target, |d| d.min(target));
                    wallet::stand_in::advance_ms(next_t.saturating_sub(now));
                }
                WorkerAction::WaitResult => {
                    let earliest_done = pending
                        .iter()
                        .map(|(d, _, _, _)| *d)
                        .min()
                        .expect("WaitResult with no pending replies");
                    wallet::stand_in::advance_ms(earliest_done.saturating_sub(now));
                }
                WorkerAction::Save => {
                    sched.mark_saved(now);
                }
                WorkerAction::Done | WorkerAction::Failed(_) => {
                    return SimReport {
                        status: sched.status_at(cache, now),
                        asked,
                        max_in_flight_observed,
                        max_allowed_observed,
                        allowed_after_replies,
                    };
                }
            }
        }
    }

    #[test]
    fn slow_stand_in_5s_keeps_one_range_in_flight() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 799; // 8 ranges of 100 blocks
        let empty = HashMap::new();

        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        assert_eq!(sched.max_in_flight(0), 1);

        let report = simulate_scheduler_stand_in(&mut cache, &mut sched, |a, b| {
            (5_000, Ok(ok_range_value(a, b, &empty)))
        });

        assert_eq!(report.status.state, "done");
        assert_eq!(report.status.error, None);
        assert_eq!(cache.next_block, tip + 1);
        assert_eq!(report.max_in_flight_observed, 1, "5 s stand-in must keep 1 range in flight");
        assert_eq!(report.max_allowed_observed, 1, "5 s stand-in must never ramp above 1");
        assert!(report.allowed_after_replies.iter().all(|&n| n == 1));
    }

    #[test]
    fn fast_stand_in_500ms_reaches_three_in_flight() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 1_199; // 12 ranges of 100 blocks
        let empty = HashMap::new();

        // 0.5 s stand-in ramps allowed in-flight: 1 (replies 1-2) -> 2 (replies 3-5) -> 3 (reply 6+).
        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        assert_eq!(sched.max_in_flight(0), 1);

        let report = simulate_scheduler_stand_in(&mut cache, &mut sched, |a, b| {
            (500, Ok(ok_range_value(a, b, &empty)))
        });

        assert_eq!(report.status.state, "done");
        assert_eq!(cache.next_block, tip + 1);
        assert_eq!(report.max_allowed_observed, 3);
        assert_eq!(
            report.allowed_after_replies[..8],
            [1, 1, 2, 2, 2, 3, 3, 3],
            "expected ramp 1 -> 2 after 3 fast replies, then 2 -> 3 after 3 more"
        );

        // Also verify 3 ranges overlap concurrently in flight once ramped (1.5 s < 3 s latency).
        wallet::stand_in::reset();
        let mut cache2 = BlockCache::empty(&d.name, pda, genesis);
        let mut sched2 = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let report2 = simulate_scheduler_stand_in(&mut cache2, &mut sched2, |a, b| {
            (1_500, Ok(ok_range_value(a, b, &empty)))
        });
        assert_eq!(report2.status.state, "done");
        assert_eq!(cache2.next_block, tip + 1);
        assert_eq!(report2.max_in_flight_observed, 3, "fast stand-in must reach 3 concurrently in flight");
    }

    #[test]
    fn timeout_on_100_blocks_halves_100_50_25_and_finishes_with_every_block() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let tip = genesis + 199; // 200 blocks

        let mut blocks = HashMap::new();
        let commitments = [
            (genesis + 12, [0x11u8; 32]),
            (genesis + 63, [0x22u8; 32]),
            (genesis + 140, [0x33u8; 32]),
            (genesis + 188, [0x44u8; 32]),
        ];
        for &(blk_num, comm) in &commitments {
            let mut raw = vec![0x01; 4];
            raw.extend_from_slice(&pda);
            raw.extend_from_slice(&comm);
            blocks.insert(blk_num, raw);
        }

        // Part A: times out on > 25-block ranges, answers 25-block ranges in 4 s (slow, so size stays 25).
        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, tip, pda, wallet::clock::now_ms());
        let report = simulate_scheduler_stand_in(&mut cache, &mut sched, |a, b| {
            let len = b - a + 1;
            if len > 25 {
                (
                    30_000,
                    Err(lez::http_transport_problem(
                        "https://lez.nameswallet.app/",
                        "timed out reading response",
                    )),
                )
            } else {
                (4_000, Ok(ok_range_value(a, b, &blocks)))
            }
        });

        assert_eq!(report.status.state, "done");
        assert_eq!(report.status.error, None);
        assert_eq!(cache.next_block, tip + 1);
        for &(blk_num, comm) in &commitments {
            assert_eq!(cache.find_commitment(&comm), Some(blk_num), "missing block {blk_num}");
        }
        let sizes: Vec<u64> = report.asked.iter().map(|(a, b)| b - a + 1).collect();
        assert_eq!(
            sizes,
            vec![100, 50, 25, 25, 25, 25, 25, 25, 25, 25],
            "asked ranges must halve 100 -> 50 -> 25 and stay at 25: {:?}",
            report.asked
        );
        assert_eq!(report.status.progress.retried, 2);

        // Part B: 5 fast (< 3 s) replies in a row double range_size back up (25 -> 50 -> 100).
        wallet::stand_in::reset();
        let tip2 = genesis + 599;
        let mut cache2 = BlockCache::empty(&d.name, pda, genesis);
        let mut sched2 = WorkerScheduler::new(genesis, tip2, pda, wallet::clock::now_ms());
        let mut first_two_timed_out = 0u32;
        let report2 = simulate_scheduler_stand_in(&mut cache2, &mut sched2, |a, b| {
            if first_two_timed_out < 2 {
                first_two_timed_out += 1;
                return (
                    30_000,
                    Err(lez::http_transport_problem(
                        "https://lez.nameswallet.app/",
                        "timed out reading response",
                    )),
                );
            }
            (500, Ok(ok_range_value(a, b, &blocks)))
        });
        assert_eq!(report2.status.state, "done");
        assert_eq!(cache2.next_block, tip2 + 1);
        let sizes2: Vec<u64> = report2.asked.iter().map(|(a, b)| b - a + 1).collect();
        // 100 (fail) -> 50 (fail) -> 5 x 25 (double to 50) -> 5 x 50 (double to 100) -> 100 -> 100 -> 25 (tail)
        assert_eq!(
            sizes2,
            vec![100, 50, 25, 25, 25, 25, 25, 50, 50, 50, 50, 50, 100, 100, 25],
            "expected 100->50->25 then doubling after 5 fast replies each step: {:?}",
            report2.asked
        );
    }

    /// Stand-in RPC with scripted `getLastBlockId` outcomes (no sleep, no network).
    struct ScriptedTipLez {
        tip_outcomes: Mutex<std::collections::VecDeque<Result<Value, Problem>>>,
        tip_calls: AtomicUsize,
        range_calls: AtomicUsize,
        range_error: Mutex<Option<Problem>>,
    }

    impl ScriptedTipLez {
        fn new(outcomes: Vec<Result<Value, Problem>>) -> Self {
            ScriptedTipLez {
                tip_outcomes: Mutex::new(outcomes.into()),
                tip_calls: AtomicUsize::new(0),
                range_calls: AtomicUsize::new(0),
                range_error: Mutex::new(None),
            }
        }
    }

    impl LezRpc for ScriptedTipLez {
        fn describe(&self) -> String {
            "https://lez.nameswallet.app/".into()
        }

        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            match method {
                "getLastBlockId" => {
                    self.tip_calls.fetch_add(1, Ordering::SeqCst);
                    self.tip_outcomes
                        .lock()
                        .unwrap()
                        .pop_front()
                        .expect("unexpected extra getLastBlockId call")
                }
                "getBlockRange" => {
                    self.range_calls.fetch_add(1, Ordering::SeqCst);
                    if let Some(err) = self.range_error.lock().unwrap().clone() {
                        return Err(err);
                    }
                    let a = params[0].as_u64().unwrap();
                    let b = params[1].as_u64().unwrap();
                    Ok(ok_range_value(a, b, &HashMap::new()))
                }
                other => Err(Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    #[test]
    fn status_slow_get_last_block_id_three_timeouts_reading_fourth_error() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r16-slow-tip");
        let path = cache_path(&dir, &d.name, &pda);

        // Pre-populate disk cache at genesis + 200 so we verify known progress is reported.
        let mut seed_cache = BlockCache::empty(&d.name, pda, genesis);
        seed_cache.next_block = genesis + 200;
        seed_cache.save(&path).unwrap();

        let timeout = || {
            Err(lez::http_transport_problem(
                "https://lez.nameswallet.app/",
                "timed out reading response",
            ))
        };

        // Part 1: three timeouts in a row, then a real answer -> never returns "error".
        let rpc = Arc::new(ScriptedTipLez::new(vec![
            timeout(),
            timeout(),
            timeout(),
            Ok(json!(genesis + 250)),
            // Part 2: four timeouts in a row after the reset -> 4th returns "error".
            timeout(),
            timeout(),
            timeout(),
            timeout(),
            // Part 3 (L4): reporting the 4th error resets the counter, so a "Try again" gets
            // 3 "reading" retries before erroring on the 4th again.
            timeout(),
            timeout(),
            timeout(),
            timeout(),
        ]));

        for i in 1..=3 {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            assert_eq!(st.state, "reading", "timeout {i} must stay reading: {st:?}");
            assert_eq!(st.error, None);
            assert_eq!(st.progress.next_block, genesis + 200);
            assert_eq!(st.note().as_deref(), Some(SLOW_ENDPOINT_NOTE));
            assert_eq!(st.to_json()["note"], SLOW_ENDPOINT_NOTE);
            assert_eq!(rpc.tip_calls.load(Ordering::SeqCst), i, "status must not retry internally");
        }

        let st_ok = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_ok.state, "done");
        assert_eq!(st_ok.error, None);
        assert_eq!(st_ok.note(), None);
        assert_eq!(st_ok.progress.next_block, genesis + 200);
        assert_eq!(st_ok.progress.target_block, genesis + 250);
        assert_eq!(rpc.tip_calls.load(Ordering::SeqCst), 4);

        // Success reset the slot's counter: 3 more timeouts stay "reading", 4th returns "error".
        for i in 1..=3 {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            assert_eq!(st.state, "reading", "post-reset timeout {i} must stay reading: {st:?}");
            assert_eq!(st.error, None);
            assert_eq!(st.note().as_deref(), Some(SLOW_ENDPOINT_NOTE));
        }
        let st_err = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_err.state, "error");
        assert_eq!(
            st_err.error.as_deref(),
            Some("could not reach https://lez.nameswallet.app/ (timed out reading response)")
        );
        assert_eq!(st_err.note(), None);
        assert_eq!(rpc.tip_calls.load(Ordering::SeqCst), 8);

        // Part 3 (L4): after returning "error" at threshold, the counter is reset so "Try again"
        // gets 3 slow-endpoint "reading" retries again before erroring on the 4th.
        for i in 1..=3 {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            assert_eq!(st.state, "reading", "after-error retry {i} must stay reading: {st:?}");
            assert_eq!(st.error, None);
            assert_eq!(st.note().as_deref(), Some(SLOW_ENDPOINT_NOTE));
        }
        let st_err2 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_err2.state, "error");
        assert_eq!(rpc.tip_calls.load(Ordering::SeqCst), 12);

        // Same reset in sync_foreground(): 3 Reading -> 4th Err -> 5th (Try again) Reading again.
        let dir_fg = tmp_dir("r21-l4-fg-tip-reset");
        let rpc_fg = Arc::new(ScriptedTipLez::new(vec![
            timeout(),
            timeout(),
            timeout(),
            timeout(),
            timeout(),
        ]));
        let mut fg_state = SyncState::default();
        for i in 1..=3 {
            let out = sync_foreground(
                rpc_fg.as_ref(),
                rpc_fg.clone(),
                &dir_fg,
                &d,
                DEFAULT_BUDGET_MS,
                &mut fg_state,
            )
            .unwrap();
            assert!(matches!(out, SyncOutcome::Reading(_)), "fg timeout {i} must return Reading");
        }
        assert!(sync_foreground(
            rpc_fg.as_ref(),
            rpc_fg.clone(),
            &dir_fg,
            &d,
            DEFAULT_BUDGET_MS,
            &mut fg_state,
        )
        .is_err());
        let after_err = sync_foreground(
            rpc_fg.as_ref(),
            rpc_fg.clone(),
            &dir_fg,
            &d,
            DEFAULT_BUDGET_MS,
            &mut fg_state,
        )
        .unwrap();
        assert!(
            matches!(after_err, SyncOutcome::Reading(_)),
            "fg retry after threshold error must start a fresh counter"
        );
        let _ = std::fs::remove_dir_all(dir_fg);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn foreground_top_up_transient_failure_hands_over_and_background_reader_finishes() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r16-fg-handover");
        let tip = genesis + 249; // 250 unread blocks (<= 500) => foreground top-up path

        let e1 = [0x55u8; 32];
        let mut rpc = ScriptedRangeLez::new(tip);
        let mut blk = vec![0x01; 4];
        blk.extend_from_slice(&pda);
        blk.extend_from_slice(&e1);
        rpc.blocks.insert(genesis + 150, blk);
        // Range 1 (genesis..genesis+99) succeeds in foreground; range 2 (genesis+100..) times out
        // once in foreground, then succeeds when the background reader carries on.
        rpc.script_errors(
            genesis + 100,
            vec![lez::http_transport_problem(
                "https://lez.nameswallet.app/",
                "timed out reading response",
            )],
        );
        let rpc = Arc::new(rpc);

        let mut fg_state = SyncState::default();
        let fg_out = sync_foreground(
            rpc.as_ref(),
            rpc.clone(),
            &dir,
            &d,
            DEFAULT_BUDGET_MS,
            &mut fg_state,
        )
        .expect("transient failure in foreground_top_up must not return an error");

        match fg_out {
            SyncOutcome::Reading(progress) => {
                assert_eq!(progress.next_block, genesis + 100);
                assert_eq!(progress.target_block, tip);
                assert_eq!(progress.note().as_deref(), Some(SLOW_ENDPOINT_NOTE));
            }
            SyncOutcome::Done(_) => panic!("expected Reading handover after transient failure"),
        }

        // The background reader started by the handover carries on and finishes every block.
        let deadline = Instant::now() + Duration::from_secs(15);
        let st_done = loop {
            let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            if st.state == "done" {
                break st;
            }
            assert_ne!(st.state, "error", "background reader failed after handover: {st:?}");
            assert!(Instant::now() < deadline, "timed out waiting for background reader after handover");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_done.progress.next_block, tip + 1);

        // Next sync_foreground sees the finished cache with every block including e1.
        let done_out = sync_foreground(
            rpc.as_ref(),
            rpc.clone(),
            &dir,
            &d,
            DEFAULT_BUDGET_MS,
            &mut fg_state,
        )
        .unwrap();
        match done_out {
            SyncOutcome::Done(cache) => {
                assert_eq!(cache.next_block, tip + 1);
                assert_eq!(cache.find_commitment(&e1), Some(genesis + 150));
            }
            SyncOutcome::Reading(p) => panic!("expected Done after background finish, got {p:?}"),
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn http_400_is_real_failure_at_once_everywhere() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let url = "https://lez.nameswallet.app/";

        // 1. Scheduler: HTTP 400 on getBlockRange fails immediately (0 retries, no halving).
        wallet::stand_in::reset();
        let rpc_sched = ScriptedRangeLez::new(genesis + 299);
        rpc_sched.script_errors(
            genesis + 100,
            vec![lez::http_status_problem(url, "getBlockRange", 400, None, "")],
        );
        let mut cache = BlockCache::empty(&d.name, pda, genesis);
        let mut sched = WorkerScheduler::new(genesis, genesis + 299, pda, wallet::clock::now_ms());
        let (st_sched, waits) = drive_scheduler_stand_in(&rpc_sched, &mut cache, &mut sched);
        assert_eq!(st_sched.state, "error");
        assert_eq!(st_sched.progress.retried, 0);
        assert_eq!(sched.range_size(), lez::MAX_RANGE);
        assert!(waits.is_empty());
        assert_eq!(st_sched.error.as_deref(), Some("https://lez.nameswallet.app/ answered HTTP 400 to getBlockRange"));

        // 2. status(): HTTP 400 on getLastBlockId returns "error" on the very first call.
        let dir_status = tmp_dir("r16-http400-status");
        let rpc_tip400 = Arc::new(ScriptedTipLez::new(vec![Err(lez::http_status_problem(
            url,
            "getLastBlockId",
            400,
            None,
            "",
        ))]));
        let st_tip = status(rpc_tip400.as_ref(), rpc_tip400.clone(), &dir_status, &d).unwrap();
        assert_eq!(st_tip.state, "error");
        assert_eq!(st_tip.note(), None);
        assert_eq!(st_tip.error.as_deref(), Some("https://lez.nameswallet.app/ answered HTTP 400 to getLastBlockId"));
        assert_eq!(rpc_tip400.tip_calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(dir_status);

        // 3. sync_foreground(): HTTP 400 on getLastBlockId returns Err immediately.
        let dir_fg_tip = tmp_dir("r16-http400-fg-tip");
        let rpc_fg_tip400 = Arc::new(ScriptedTipLez::new(vec![Err(lez::http_status_problem(
            url,
            "getLastBlockId",
            400,
            None,
            "",
        ))]));
        let mut state_tip = SyncState::default();
        let err_fg_tip = sync_foreground(
            rpc_fg_tip400.as_ref(),
            rpc_fg_tip400.clone(),
            &dir_fg_tip,
            &d,
            DEFAULT_BUDGET_MS,
            &mut state_tip,
        )
        .unwrap_err();
        assert_eq!(err_fg_tip.message, "https://lez.nameswallet.app/ answered HTTP 400 to getLastBlockId");
        assert!(!err_fg_tip.is_transient());
        let _ = std::fs::remove_dir_all(dir_fg_tip);

        // 4. sync_foreground() / foreground_top_up(): HTTP 400 on getBlockRange returns Err
        //    immediately without handing over to the background worker.
        let dir_fg_range = tmp_dir("r16-http400-fg-range");
        let rpc_fg_range400 = Arc::new(ScriptedRangeLez::new(genesis + 249));
        rpc_fg_range400.script_errors(
            genesis + 100,
            vec![lez::http_status_problem(url, "getBlockRange", 400, None, "")],
        );
        let mut state_range = SyncState::default();
        let err_fg_range = sync_foreground(
            rpc_fg_range400.as_ref(),
            rpc_fg_range400.clone(),
            &dir_fg_range,
            &d,
            DEFAULT_BUDGET_MS,
            &mut state_range,
        )
        .unwrap_err();
        assert_eq!(err_fg_range.message, "https://lez.nameswallet.app/ answered HTTP 400 to getBlockRange");
        assert!(!err_fg_range.is_transient());
        // No background worker was started, and range 1's unbroken prefix was saved.
        assert!(!reader_for(&dir_fg_range).control.lock().unwrap().thread_running);
        let saved = BlockCache::load(&cache_path(&dir_fg_range, &d.name, &pda), &d.name, pda, genesis);
        assert_eq!(saved.next_block, genesis + 100);
        let _ = std::fs::remove_dir_all(dir_fg_range);
    }

    #[test]
    fn u64_max_block_heights_are_refused_and_boundary_loops_terminate() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);

        // 1. status() and sync_foreground() refuse getLastBlockId >= u64::MAX - 1_000_000 as a real error.
        for bad_tip in [lez::MAX_BLOCK_HEIGHT, u64::MAX] {
            let dir_st = tmp_dir(&format!("m3-tip-st-{bad_tip}"));
            let rpc_st = Arc::new(ScriptedTipLez::new(vec![Ok(json!(bad_tip))]));
            let st = status(rpc_st.as_ref(), rpc_st.clone(), &dir_st, &d).unwrap();
            assert_eq!(st.state, "error", "tip {bad_tip} must be a real error in status()");
            assert!(st.error.as_deref().unwrap_or("").contains("out-of-range"), "{st:?}");
            let _ = std::fs::remove_dir_all(dir_st);

            let dir_fg = tmp_dir(&format!("m3-tip-fg-{bad_tip}"));
            let rpc_fg = Arc::new(ScriptedTipLez::new(vec![Ok(json!(bad_tip))]));
            let mut state = SyncState::default();
            let err = sync_foreground(
                rpc_fg.as_ref(),
                rpc_fg.clone(),
                &dir_fg,
                &d,
                DEFAULT_BUDGET_MS,
                &mut state,
            )
            .unwrap_err();
            assert!(!err.is_transient(), "tip {bad_tip} must not be transient: {err:?}");
            assert!(err.message.contains("out-of-range"), "{err:?}");
            let _ = std::fs::remove_dir_all(dir_fg);
        }

        // 2. parse_range_response rejects reversed and full-u64 ranges without panicking.
        assert!(matches!(parse_range_response(10, 5, &json!([]), &pda), RangeOutcome::FatalErr { .. }));
        assert!(matches!(parse_range_response(0, u64::MAX, &json!([]), &pda), RangeOutcome::FatalErr { .. }));

        // 3. WorkerScheduler at target_block == u64::MAX: split loop on transient failure,
        //    take_dispatch, and drain_completed all terminate cleanly without spinning.
        let start = u64::MAX - 99;
        let mut cache = BlockCache::empty(&d.name, pda, start);
        let mut sched = WorkerScheduler::new(start, u64::MAX, pda, 0);
        assert_eq!(sched.next_action(&cache, 0), WorkerAction::Dispatch(start, u64::MAX));
        // Transient failure splits (u64::MAX - 99 ..= u64::MAX) into 50-block halves without looping forever.
        sched.on_response(
            start,
            u64::MAX,
            Err(lez::http_transport_problem("https://lez.nameswallet.app/", "timed out")),
            &mut cache,
            100,
        );
        assert_eq!(sched.range_size(), 50);
        let mut t = 10_000u64;
        let mut dispatched = Vec::new();
        for _ in 0..10 {
            match sched.next_action(&cache, t) {
                WorkerAction::Dispatch(a, b) => {
                    dispatched.push((a, b));
                    let empty: HashMap<u64, Vec<u8>> = HashMap::new();
                    sched.on_response(a, b, Ok(ok_range_value(a, b, &empty)), &mut cache, t + 100);
                    t += 1_000;
                }
                WorkerAction::Wait(w) => t += w,
                WorkerAction::Save => sched.mark_saved(t),
                WorkerAction::Done => break,
                other => panic!("unexpected action at u64::MAX boundary: {other:?}"),
            }
        }
        assert_eq!(dispatched, vec![(u64::MAX - 99, u64::MAX - 50), (u64::MAX - 49, u64::MAX)]);
        assert_eq!(sched.next_action(&cache, t), WorkerAction::Done);
        assert_eq!(sched.status_at(&cache, t).state, "done");

        // 4. foreground_top_up at tip == u64::MAX stops cleanly without spinning.
        struct MaxBlocksRpc;
        impl lez::LezRpc for MaxBlocksRpc {
            fn describe(&self) -> String { "max-blocks".into() }
            fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
                assert_eq!(method, "getBlockRange");
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                Ok(Value::Array((a..=b).map(|_| json!([1, 2])).collect()))
            }
        }
        let dir_top = tmp_dir("m3-fg-topup-max");
        let path_top = cache_path(&dir_top, &d.name, &pda);
        let mut top_cache = BlockCache::empty(&d.name, pda, u64::MAX - 2);
        let pacer = pacer_for(&dir_top);
        let mut last_range = None;
        let out = foreground_top_up(
            &MaxBlocksRpc,
            &pacer,
            &mut top_cache,
            &path_top,
            &pda,
            u64::MAX - 2,
            u64::MAX,
            None,
            DEFAULT_BUDGET_MS,
            &mut last_range,
            true,
        )
        .unwrap();
        assert!(matches!(out, TopUpOutcome::Done(_)));
        let _ = std::fs::remove_dir_all(dir_top);
    }

    #[test]
    fn acquire_for_scan_bounds_waits_and_sync_foreground_returns_immediately_when_yielding() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);

        // 1. acquire_for_scan bounds in_flight waits by remaining scan budget (never waits unboundedly).
        let pacer = Arc::new(BlockPacer::new());
        {
            let mut g = pacer.state.lock().unwrap();
            g.in_flight = MAX_IN_FLIGHT;
        }
        let t0 = Instant::now();
        let acq_cap = pacer.acquire_for_scan(20_000, 40);
        assert!(matches!(acq_cap, ScanAcquire::BudgetExceeded));
        assert!(t0.elapsed() < Duration::from_secs(2), "in_flight wait exceeded budget bound");

        // 2. acquire_for_scan bounds 429 waits by remaining scan budget even when max_rl_wait_ms is larger.
        {
            let mut g = pacer.state.lock().unwrap();
            g.in_flight = 0;
            g.paused_until = Some(Instant::now() + Duration::from_secs(10));
        }
        let t1 = Instant::now();
        let acq_rl = pacer.acquire_for_scan(20_000, 2_000);
        assert!(matches!(acq_rl, ScanAcquire::RateLimited { .. }));
        assert!(t1.elapsed() < Duration::from_secs(1), "429 wait must fail immediately when exceeding scan budget");

        // 3. sync_foreground returns Reading(OtherBridge) immediately when the deployment's worker
        //    is running and yielding, even while the worker still holds slot.cache.
        let dir = tmp_dir("m4-sync-fg-yielding");
        let path = cache_path(&dir, &d.name, &pda);
        let reader = reader_for(&dir);
        let slot = reader.get_slot(&path);
        {
            let mut snap = slot.status.lock().unwrap();
            snap.running = true;
            snap.yielding = true;
            snap.initialized = true;
            snap.next_block = genesis + 200;
            snap.target_block = genesis + 800;
            snap.calls = 2;
            snap.retried = 0;
        }
        // Hold slot.cache on another thread (simulating run_single_deployment joining slow helpers).
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let slot_bg = slot.clone();
        let holder = std::thread::spawn(move || {
            let _guard = slot_bg.cache.lock().unwrap();
            let _ = locked_tx.send(());
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();

        let rpc = Arc::new(ScriptedTipLez::new(vec![Ok(json!(genesis + 900))]));
        let mut state = SyncState::default();
        let t2 = Instant::now();
        let outcome = sync_foreground(
            rpc.as_ref(),
            rpc.clone(),
            &dir,
            &d,
            DEFAULT_BUDGET_MS,
            &mut state,
        )
        .unwrap();
        assert!(t2.elapsed() < Duration::from_secs(1), "sync_foreground blocked on slot.cache while yielding");
        match outcome {
            SyncOutcome::Reading(progress) => {
                assert_eq!(progress.waiting, Some(ScanWaiting::OtherBridge));
                assert_eq!(progress.next_block, genesis + 200);
                assert_eq!(progress.target_block, genesis + 900);
            }
            SyncOutcome::Done(_) => panic!("expected SyncOutcome::Reading while worker is yielding"),
        }

        let _ = release_tx.send(());
        let _ = holder.join();
        {
            let mut snap = slot.status.lock().unwrap();
            snap.running = false;
            snap.yielding = false;
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn scheduler_caps_completed_lookahead_and_parse_range_skips_oversized_block() {
        let pda = [0xabu8; 32];

        // 1. parse_range_response skips a single block over 4 MB with PartialErr, keeping earlier blocks.
        let huge_b64 = "A".repeat(((crate::util::MAX_SINGLE_BLOCK_BYTES / 3) + 2) * 4);
        let reply = json!([pda.to_vec(), huge_b64, pda.to_vec()]);
        match parse_range_response(50, 52, &reply, &pda) {
            RangeOutcome::PartialErr { read_count, bridge_blocks, error } => {
                assert_eq!(read_count, 1, "only block 50 before oversized block 51 should be counted");
                assert_eq!(bridge_blocks.len(), 1);
                assert_eq!(bridge_blocks[0].block, 50);
                assert!(error.contains("block 51") && error.contains(&format!("larger than {} MB", crate::util::MAX_SINGLE_BLOCK_BYTES / (1024 * 1024))), "{error}");
            }
            other => panic!("expected PartialErr for >4 MB block, got {other:?}"),
        }

        // 2. WorkerScheduler caps completed lookahead at MAX_COMPLETED_LOOKAHEAD while still retrying earlier work.
        let mut cache = BlockCache::empty("test-lookahead", pda, 100);
        let mut sched = WorkerScheduler::new(100, 10_000, pda, 0);
        // Step up allowed_in_flight to 2 with 3 fast replies (100..=399).
        let mut now = 0u64;
        for _ in 0..3 {
            let (a, b) = match sched.next_action(&cache, now) {
                WorkerAction::Dispatch(a, b) => (a, b),
                WorkerAction::Wait(ms) => {
                    now += ms;
                    match sched.next_action(&cache, now) {
                        WorkerAction::Dispatch(a, b) => (a, b),
                        other => panic!("expected Dispatch, got {other:?}"),
                    }
                }
                other => panic!("expected Dispatch, got {other:?}"),
            };
            let empty_range = Value::Array(vec![Value::Array(Vec::new()); (b - a + 1) as usize]);
            sched.on_response(a, b, Ok(empty_range), &mut cache, now + 10);
            now += MIN_RANGE_INTERVAL_MS;
        }
        assert_eq!(cache.next_block, 400);
        assert!(sched.max_in_flight(now) >= 2);

        // Dispatch slow range [400..499] and keep it in flight while completing MAX_COMPLETED_LOOKAHEAD ahead ranges.
        let (slow_a, slow_b) = match sched.next_action(&cache, now) {
            WorkerAction::Dispatch(a, b) => (a, b),
            other => panic!("expected slow range dispatch, got {other:?}"),
        };
        assert_eq!((slow_a, slow_b), (400, 499));
        for i in 0..MAX_COMPLETED_LOOKAHEAD {
            now += MIN_RANGE_INTERVAL_MS;
            let (a, b) = match sched.next_action(&cache, now) {
                WorkerAction::Dispatch(a, b) => (a, b),
                other => panic!("expected ahead dispatch #{i}, got {other:?}"),
            };
            let empty_range = Value::Array(vec![Value::Array(Vec::new()); (b - a + 1) as usize]);
            sched.on_response(a, b, Ok(empty_range), &mut cache, now + 10);
        }
        assert_eq!(sched.completed_len(), MAX_COMPLETED_LOOKAHEAD);

        // Once completed reaches MAX_COMPLETED_LOOKAHEAD, no more lookahead ranges are dispatched.
        now += MIN_RANGE_INTERVAL_MS;
        sched.mark_saved(now);
        assert_eq!(
            sched.next_action(&cache, now),
            WorkerAction::WaitResult,
            "scheduler must pause new lookahead dispatches at MAX_COMPLETED_LOOKAHEAD"
        );
        assert_eq!(
            sched.next_work_step(&cache, now),
            WorkStep::WaitResult,
            "live work loop must also pause new lookahead dispatches at MAX_COMPLETED_LOOKAHEAD"
        );

        // If the slow range fails transiently while completed is at the cap, its retry is still dispatched (no deadlock).
        sched.on_response(slow_a, slow_b, Err(Problem::transient("unreachable", "timeout".into())), &mut cache, now + 10);
        assert_eq!(sched.completed_len(), MAX_COMPLETED_LOOKAHEAD);
        now += 3_000; // past first retry backoff
        sched.mark_saved(now);
        let (ra, rb) = match sched.next_action(&cache, now) {
            WorkerAction::Dispatch(a, b) => (a, b),
            other => panic!("retry must still dispatch when completed is at cap, got {other:?}"),
        };
        assert_eq!(ra, slow_a);
        // Finish the split pieces of [slow_a..=slow_b].
        let mut cur_a = ra;
        let mut cur_b = rb;
        loop {
            let chunk = Value::Array(vec![Value::Array(Vec::new()); (cur_b - cur_a + 1) as usize]);
            sched.on_response(cur_a, cur_b, Ok(chunk), &mut cache, now + 10);
            if cur_b == slow_b {
                break;
            }
            now += MIN_RANGE_INTERVAL_MS;
            sched.mark_saved(now);
            match sched.next_action(&cache, now) {
                WorkerAction::Dispatch(a, b) => {
                    cur_a = a;
                    cur_b = b;
                }
                other => panic!("expected next retry piece, got {other:?}"),
            }
        }
        assert_eq!(sched.completed_len(), 0);
        assert_eq!(cache.next_block, 400 + ((MAX_COMPLETED_LOOKAHEAD as u64 + 1) * lez::MAX_RANGE));
        now += MIN_RANGE_INTERVAL_MS;
        sched.mark_saved(now);
        assert!(matches!(sched.next_action(&cache, now), WorkerAction::Dispatch(_, _)));
    }

    fn reset_backups_beside(path: &Path) -> Vec<PathBuf> {
        let dir = path.parent().unwrap();
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let prefix = format!("{stem}.reset-");
        let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
            })
            .collect();
        out.sort();
        out
    }

    struct ProbeTestLez {
        id: usize,
        tip: Mutex<u64>,
        finalized: Mutex<Option<u64>>,
        tip_calls: AtomicUsize,
        finalized_calls: AtomicUsize,
        blocks: Mutex<HashMap<u64, Vec<u8>>>,
        missing_above_tip: Mutex<bool>,
        refuse_missing: Mutex<bool>,
        next_finalized_replies: Mutex<std::collections::VecDeque<Result<Value, Problem>>>,
        next_range_replies: Mutex<std::collections::VecDeque<Result<Value, Problem>>>,
        ranges: Mutex<Vec<(u64, u64)>>,
    }

    impl ProbeTestLez {
        fn new(tip: u64) -> Self {
            static NEXT_ID: AtomicUsize = AtomicUsize::new(1);
            ProbeTestLez {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                tip: Mutex::new(tip),
                finalized: Mutex::new(None),
                tip_calls: AtomicUsize::new(0),
                finalized_calls: AtomicUsize::new(0),
                blocks: Mutex::new(HashMap::new()),
                missing_above_tip: Mutex::new(false),
                refuse_missing: Mutex::new(false),
                next_finalized_replies: Mutex::new(std::collections::VecDeque::new()),
                next_range_replies: Mutex::new(std::collections::VecDeque::new()),
                ranges: Mutex::new(Vec::new()),
            }
        }
    }

    impl LezRpc for ProbeTestLez {
        fn describe(&self) -> String {
            format!("probe-test-lez-{}", self.id)
        }
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            match method {
                "getLastBlockId" => {
                    self.tip_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(json!(*self.tip.lock().unwrap()))
                }
                "getLastFinalizedBlockId" => {
                    self.finalized_calls.fetch_add(1, Ordering::SeqCst);
                    if let Some(scripted) = self.next_finalized_replies.lock().unwrap().pop_front() {
                        return scripted;
                    }
                    match *self.finalized.lock().unwrap() {
                        Some(h) => Ok(json!(h)),
                        None => Err(Problem::new("refused", "method not found: getLastFinalizedBlockId".to_owned())),
                    }
                }
                "getBlockRange" => {
                    let a = params[0].as_u64().unwrap();
                    let b = params[1].as_u64().unwrap();
                    self.ranges.lock().unwrap().push((a, b));
                    if let Some(scripted) = self.next_range_replies.lock().unwrap().pop_front() {
                        return scripted;
                    }
                    let tip = *self.tip.lock().unwrap();
                    if *self.missing_above_tip.lock().unwrap() && a > tip {
                        if *self.refuse_missing.lock().unwrap() {
                            return Err(Problem::new("refused", format!("block {a} does not exist")));
                        }
                        return Ok(Value::Array(Vec::new()));
                    }
                    let blocks = self.blocks.lock().unwrap();
                    let arr: Vec<Value> = (a..=b)
                        .map(|i| {
                            let bytes = blocks.get(&i).cloned().unwrap_or_else(|| vec![0xaa, 0xbb]);
                            Value::from(bytes.into_iter().map(|x| json!(x)).collect::<Vec<_>>())
                        })
                        .collect();
                    Ok(Value::Array(arr))
                }
                other => Err(Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    #[test]
    fn r30_lagging_tip_with_same_bytes_keeps_cache_and_reports_reading() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r30-lagging-same");
        let path = cache_path(&dir, &d.name, &pda);

        let e1 = [0x11u8; 32];
        let mut b20 = vec![0x01; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&e1);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis, vec![0xde, 0xad, 0xbe, 0xef]);
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20.clone());

        let mut state = SyncState::default();
        let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        assert_eq!(c0.next_block, genesis + 50);
        assert_eq!(c0.blocks.len(), 1);
        assert_eq!(c0.genesis_hash, Some(util::sha256(&[&[0xde, 0xad, 0xbe, 0xef]])));

        // Case A: lagging RPC reports tip = genesis + 30 (newest cached block <= tip is genesis + 20).
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 30;
        let st_a = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_a.state, "reading", "lagging tip must report reading: {st_a:?}");
        assert_eq!(st_a.progress.next_block, genesis + 50, "cache watermark must not shrink");
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 20, genesis + 20)]);
        assert!(reset_backups_beside(&path).is_empty(), "no reset backup on lagging RPC");

        // Case B (30 s later): lagging RPC reports tip = genesis + 5 (no cached bridge block <= tip -> probes genesis).
        clock.advance_s(30);
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 5;
        let SyncOutcome::Reading(prog_b) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on lagging tip");
        };
        assert_eq!(prog_b.next_block, genesis + 50);
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis, genesis)]);
        assert!(reset_backups_beside(&path).is_empty(), "no reset backup when genesis bytes match");

        // Cache on disk is completely intact and resumes from genesis + 50 once tip catches up.
        let reloaded = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(reloaded.next_block, genesis + 50);
        assert_eq!(reloaded.find_commitment(&e1), Some(genesis + 20));
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 55;
        let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done once lagging RPC caught up");
        };
        assert_eq!(c1.next_block, genesis + 56);
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 50 - HEAD_REREAD_BLOCKS, genesis + 55)]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r30_reset_below_watermark_wipes_keeps_one_time_backup_and_shows_plain_note() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r30-reset-below");
        let path = cache_path(&dir, &d.name, &pda);

        let e_old = [0x33u8; 32];
        let mut b20_old = vec![0x01; 8];
        b20_old.extend_from_slice(&pda);
        b20_old.extend_from_slice(&e_old);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis, vec![0x10, 0x20]);
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20_old);

        let mut state = SyncState::default();
        let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        assert_eq!(c0.next_block, genesis + 50);
        let old_file_bytes = std::fs::read(&path).unwrap();

        // Scenario 1: Chain restarted at tip < genesis (block `genesis` does not exist on the new chain).
        // First read only suspects a reset; second agreeing read >= 30 s later confirms and wipes.
        *rpc.tip.lock().unwrap() = 5;
        *rpc.missing_above_tip.lock().unwrap() = true;
        let st_suspect = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_suspect.state, "reading", "{st_suspect:?}");
        assert_eq!(st_suspect.progress.next_block, genesis + 50, "first bad read must not wipe cache");
        assert_ne!(st_suspect.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());

        clock.advance_s(30);
        let st_reset = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_reset.state, "reading", "{st_reset:?}");
        assert_eq!(st_reset.progress.next_block, genesis);
        assert_eq!(st_reset.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(st_reset.to_json()["note"], CHAIN_RESTARTED_NOTE);

        // One-time backup copy of the old cache file exists beside it (mode 0600, exact old bytes).
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1, "expected exactly one backup copy: {backups:?}");
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_file_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let wiped = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(wiped.next_block, genesis);
        assert!(wiped.blocks.is_empty());

        // Scenario 2: Chain restarted below watermark with DIFFERENT bytes at cached block genesis + 20.
        let dir2 = tmp_dir("r30-reset-below-diff");
        let path2 = cache_path(&dir2, &d.name, &pda);
        let e_new = [0x44u8; 32];
        let mut b15_new = vec![0x09; 8];
        b15_new.extend_from_slice(&pda);
        b15_new.extend_from_slice(&e_new);

        let rpc2 = Arc::new(ProbeTestLez::new(genesis + 49));
        let mut b20_v1 = vec![0x01; 8];
        b20_v1.extend_from_slice(&pda);
        b20_v1.extend_from_slice(&e_old);
        rpc2.blocks.lock().unwrap().insert(genesis + 20, b20_v1);
        let mut state2 = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc2.as_ref(), rpc2.clone(), &dir2, &d, 5_000, &mut state2).unwrap() else {
            panic!("expected initial Done");
        };
        let old_bytes2 = std::fs::read(&path2).unwrap();

        // Replace chain with new history at tip = genesis + 30 (below watermark genesis + 50).
        {
            let mut bm = rpc2.blocks.lock().unwrap();
            bm.clear();
            bm.insert(genesis + 15, b15_new);
            bm.insert(genesis + 20, vec![0x77, 0x88, 0x99]);
        }
        *rpc2.tip.lock().unwrap() = genesis + 30;
        let SyncOutcome::Reading(prog_suspect) = sync_foreground(rpc2.as_ref(), rpc2.clone(), &dir2, &d, 5_000, &mut state2).unwrap() else {
            panic!("expected Reading on suspected reset");
        };
        assert_eq!(prog_suspect.next_block, genesis + 50, "first mismatch must not wipe cache");
        assert_ne!(prog_suspect.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path2).is_empty());

        clock.advance_s(30);
        let SyncOutcome::Reading(prog) = sync_foreground(rpc2.as_ref(), rpc2.clone(), &dir2, &d, 5_000, &mut state2).unwrap() else {
            panic!("expected Reading with restart note on confirmed reset");
        };
        assert_eq!(prog.next_block, genesis);
        assert_eq!(prog.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        let backups2 = reset_backups_beside(&path2);
        assert_eq!(backups2.len(), 1);
        assert_eq!(std::fs::read(&backups2[0]).unwrap(), old_bytes2);

        // Next sync reads the new chain from genesis and sees the new block, not the old one.
        let SyncOutcome::Done(c_new) = sync_foreground(rpc2.as_ref(), rpc2.clone(), &dir2, &d, 5_000, &mut state2).unwrap() else {
            panic!("expected Done on fresh chain after reset");
        };
        assert_eq!(c_new.next_block, genesis + 31);
        assert_eq!(c_new.find_commitment(&e_old), None);
        assert_eq!(c_new.find_commitment(&e_new), Some(genesis + 15));

        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn r30_reset_already_taller_than_watermark_is_caught_by_first_sync_check() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r30-reset-taller");
        let path = cache_path(&dir, &d.name, &pda);

        let e_old = [0x55u8; 32];
        let mut b25_old = vec![0x02; 8];
        b25_old.extend_from_slice(&pda);
        b25_old.extend_from_slice(&e_old);

        // Process 1: syncs blocks genesis..genesis+50 and saves cache to disk.
        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 25, b25_old);
        let mut state = SyncState::default();
        let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done in process 1");
        };
        assert_eq!(c0.next_block, genesis + 50);
        let old_file_bytes = std::fs::read(&path).unwrap();

        // Chain restarts and grows ALREADY TALLER than our watermark (tip = genesis + 80 > genesis + 50).
        let e_new = [0x66u8; 32];
        let mut b10_new = vec![0x03; 8];
        b10_new.extend_from_slice(&pda);
        b10_new.extend_from_slice(&e_new);
        {
            let mut bm = rpc.blocks.lock().unwrap();
            bm.clear();
            bm.insert(genesis + 10, b10_new);
            bm.insert(genesis + 25, vec![0xfe, 0xed]); // different bytes at cached block!
        }
        *rpc.tip.lock().unwrap() = genesis + 80;

        // Simulate process 2 restart (fresh SharedCache with verified_this_process = false).
        reset_process_check_for_test(&dir, &path);
        rpc.ranges.lock().unwrap().clear();

        // First sync of process 2 re-reads newest cached block (genesis + 25): first mismatch only suspects.
        let SyncOutcome::Reading(prog_suspect) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on suspected first-sync reset");
        };
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 25, genesis + 25)]);
        assert_eq!(prog_suspect.next_block, genesis + 50);
        assert_ne!(prog_suspect.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());

        // Second agreeing read 30 s later confirms the reset and wipes with backup.
        clock.advance_s(30);
        let SyncOutcome::Reading(prog) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading with restart note on confirmed first-sync reset");
        };
        assert_eq!(
            *rpc.ranges.lock().unwrap(),
            vec![(genesis + 25, genesis + 25), (genesis + 25, genesis + 25)]
        );
        assert_eq!(prog.next_block, genesis);
        assert_eq!(prog.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_file_bytes);

        // Next sync reads the whole new chain from genesis..=genesis+80 cleanly.
        let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done reading new chain from genesis");
        };
        assert_eq!(c1.next_block, genesis + 81);
        assert_eq!(c1.find_commitment(&e_old), None);
        assert_eq!(c1.find_commitment(&e_new), Some(genesis + 10));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r30_outage_during_reset_check_keeps_cache_shows_outage_note_and_rechecks_later() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r30-check-outage");
        let path = cache_path(&dir, &d.name, &pda);

        let e_old = [0x77u8; 32];
        let mut b20_old = vec![0x04; 8];
        b20_old.extend_from_slice(&pda);
        b20_old.extend_from_slice(&e_old);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20_old);
        let mut state = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };

        // Simulate new process on a restarted (taller) chain, but every failure kind hits the probe first!
        {
            let mut bm = rpc.blocks.lock().unwrap();
            bm.clear();
            bm.insert(genesis + 20, vec![0xba, 0xad]);
        }
        *rpc.tip.lock().unwrap() = genesis + 70;
        reset_process_check_for_test(&dir, &path);

        let outages: Vec<Result<Value, Problem>> = vec![
            Err(lez::http_transport_problem("https://lez.example/", "timed out reading response")),
            Err(lez::http_status_problem("https://lez.example/", "getBlockRange", 429, Some(6), r#"{"error":{"message":"slow down"}}"#)),
            Err(lez::http_status_problem("https://lez.example/", "getBlockRange", 503, None, "<html>503</html>")),
            Err(lez::http_body_problem("https://lez.example/", &std::io::Error::new(std::io::ErrorKind::InvalidData, "not json"))),
            Ok(json!({"unexpected": "garbage"})),
        ];
        for o in outages {
            rpc.next_range_replies.lock().unwrap().push_back(o);
        }

        // All 5 outages MUST keep the cache untouched, create 0 backups, show plain outage/wait status,
        // and leave the first-sync check pending!
        for i in 0..5 {
            let SyncOutcome::Reading(p) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("outage {i} must return Reading, never Done or Err");
            };
            assert_eq!(p.next_block, genesis + 50, "outage {i} must NEVER wipe cache");
            assert_ne!(p.note().as_deref(), Some(CHAIN_RESTARTED_NOTE), "outage {i} must NOT report chain restart");
            if i == 1 {
                assert_eq!(p.waiting, Some(ScanWaiting::RateLimited { seconds: 6 }));
            } else {
                let note = p.note().expect("outage must show plain note");
                assert!(!crate::retry::has_raw_error_details(&note), "outage note leaked raw error: {note:?}");
            }
            assert!(reset_backups_beside(&path).is_empty(), "outage {i} must NOT create reset backup");
            let on_disk = BlockCache::load(&path, &d.name, pda, genesis);
            assert_eq!(on_disk.next_block, genesis + 50);
            assert_eq!(on_disk.find_commitment(&e_old), Some(genesis + 20));
        }

        // Outage clears -> first non-outage probe suspects reset (no wipe yet).
        let SyncOutcome::Reading(p_suspect) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on suspected reset after outage cleared");
        };
        assert_eq!(p_suspect.next_block, genesis + 50);
        assert_ne!(p_suspect.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());

        // Second agreeing read 30 s later confirms the real reset!
        clock.advance_s(30);
        let SyncOutcome::Reading(p_reset) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading with restart note on second agreeing probe");
        };
        assert_eq!(p_reset.next_block, genesis);
        assert_eq!(p_reset.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(reset_backups_beside(&path).len(), 1);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r31_empty_reply_then_right_bytes_does_not_wipe_cache() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r31-empty-then-ok");
        let path = cache_path(&dir, &d.name, &pda);

        let e1 = [0x12u8; 32];
        let mut b20 = vec![0x01; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&e1);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20);
        let mut state = SyncState::default();
        let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        assert_eq!(c0.next_block, genesis + 50);

        // Lagging tip = genesis + 30; first probe gets an empty list `[]` (as from a lagging backend node).
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 30;
        rpc.next_range_replies.lock().unwrap().push_back(Ok(Value::Array(Vec::new())));

        let st1 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st1.state, "reading");
        assert_eq!(st1.progress.next_block, genesis + 50, "single empty reply must NOT wipe cache");
        assert_ne!(st1.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(
            suspected_reset_for_test(&dir, &path),
            Some(SuspectedReset {
                probe_block: genesis + 20,
                seen: ResetEvidence::EmptyRange,
                at_ms: 1_700_000_000_000,
            })
        );

        // Within 30 s: paced (no extra probe call), cache still intact.
        clock.advance_s(15);
        let st_mid = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_mid.state, "reading");
        assert_eq!(st_mid.progress.next_block, genesis + 50);
        assert_eq!(rpc.ranges.lock().unwrap().len(), 1);
        assert!(suspected_reset_for_test(&dir, &path).is_some());

        // At 30 s: fresh getLastBlockId + second probe gets the RIGHT bytes -> clears suspicion, NO wipe.
        clock.advance_s(15);
        let tip_before = rpc.tip_calls.load(Ordering::SeqCst);
        let st2 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(rpc.tip_calls.load(Ordering::SeqCst), tip_before + 1);
        assert_eq!(st2.state, "reading");
        assert_eq!(st2.progress.next_block, genesis + 50);
        assert_eq!(rpc.ranges.lock().unwrap().len(), 2);
        assert_eq!(suspected_reset_for_test(&dir, &path), None, "SameChain must clear suspicion");
        assert!(reset_backups_beside(&path).is_empty());

        // Non-transient `refused` once then right bytes 30 s later also does NOT wipe.
        clock.advance_s(30);
        rpc.next_range_replies
            .lock()
            .unwrap()
            .push_back(Err(Problem::new("refused", "block not found".to_owned())));
        let st_ref = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_ref.state, "reading");
        assert_eq!(st_ref.progress.next_block, genesis + 50);
        assert!(matches!(
            suspected_reset_for_test(&dir, &path),
            Some(SuspectedReset { seen: ResetEvidence::Refused(_), .. })
        ));
        clock.advance_s(30);
        let st_ok = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_ok.state, "reading");
        assert_eq!(st_ok.progress.next_block, genesis + 50);
        assert_eq!(suspected_reset_for_test(&dir, &path), None);
        assert!(reset_backups_beside(&path).is_empty());

        // Once tip catches up, sync resumes cleanly from genesis + 50 with the cached block intact.
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 55;
        let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done once tip catches up");
        };
        assert_eq!(c1.next_block, genesis + 56);
        assert_eq!(c1.find_commitment(&e1), Some(genesis + 20));
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 50 - HEAD_REREAD_BLOCKS, genesis + 55)]);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r31_empty_reply_twice_30s_apart_wipes_keeps_backup_and_shows_note() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r31-empty-twice");
        let path = cache_path(&dir, &d.name, &pda);

        let e_old = [0x23u8; 32];
        let mut b20 = vec![0x02; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&e_old);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20);
        let mut state = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        let old_file_bytes = std::fs::read(&path).unwrap();

        // Lagging tip = genesis + 30; both probes return empty list `[]` for block genesis + 20 <= tip.
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 30;
        rpc.next_range_replies.lock().unwrap().push_back(Ok(Value::Array(Vec::new())));
        rpc.next_range_replies.lock().unwrap().push_back(Ok(Value::Array(Vec::new())));

        // Probe 1 at t = 0: suspected reset, cache kept, 0 backups.
        let st1 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st1.state, "reading");
        assert_eq!(st1.progress.next_block, genesis + 50);
        assert_ne!(st1.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(rpc.ranges.lock().unwrap().len(), 1);

        // At t = 29 s (< 30 s): paced, no second probe yet, still no wipe.
        clock.advance_s(29);
        let st_early = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_early.state, "reading");
        assert_eq!(st_early.progress.next_block, genesis + 50);
        assert_ne!(st_early.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(rpc.ranges.lock().unwrap().len(), 1);
        assert!(reset_backups_beside(&path).is_empty());

        // At t = 30 s: fresh getLastBlockId + second empty reply for genesis + 20 <= 30 -> confirmed reset!
        clock.advance_s(1);
        let tip_before = rpc.tip_calls.load(Ordering::SeqCst);
        let st2 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(rpc.tip_calls.load(Ordering::SeqCst), tip_before + 1);
        assert_eq!(rpc.ranges.lock().unwrap().len(), 2);
        assert_eq!(st2.state, "reading");
        assert_eq!(st2.progress.next_block, genesis);
        assert_eq!(st2.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(st2.to_json()["note"], CHAIN_RESTARTED_NOTE);
        assert_eq!(suspected_reset_for_test(&dir, &path), None);

        // Backup copy kept beside cache file (mode 0600, exact old bytes) and cache wiped to genesis.
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1, "expected one-time backup: {backups:?}");
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_file_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let wiped = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(wiped.next_block, genesis);
        assert!(wiped.blocks.is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r31_different_bytes_then_right_bytes_does_not_wipe_cache() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r31-diff-then-ok");
        let path = cache_path(&dir, &d.name, &pda);

        let e1 = [0x34u8; 32];
        let mut b20 = vec![0x03; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&e1);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20);
        let mut state = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };

        // First probe sees different bytes for block genesis + 20; second probe 30 s later sees the right bytes.
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 30;
        rpc.next_range_replies
            .lock()
            .unwrap()
            .push_back(Ok(json!([[0xde, 0xad, 0xbe, 0xef]])));

        let st1 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st1.state, "reading");
        assert_eq!(st1.progress.next_block, genesis + 50, "different bytes alone must NOT wipe on first read");
        assert_ne!(st1.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(
            suspected_reset_for_test(&dir, &path),
            Some(SuspectedReset {
                probe_block: genesis + 20,
                seen: ResetEvidence::DifferentBytes,
                at_ms: 1_700_000_000_000,
            })
        );

        clock.advance_s(30);
        let st2 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st2.state, "reading");
        assert_eq!(st2.progress.next_block, genesis + 50);
        assert_eq!(suspected_reset_for_test(&dir, &path), None);
        assert!(reset_backups_beside(&path).is_empty());

        // Cache on disk is intact and resumes cleanly once tip catches up.
        let reloaded = BlockCache::load(&path, &d.name, pda, genesis);
        assert_eq!(reloaded.next_block, genesis + 50);
        assert_eq!(reloaded.find_commitment(&e1), Some(genesis + 20));
        *rpc.tip.lock().unwrap() = genesis + 55;
        let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done on recovery");
        };
        assert_eq!(c1.next_block, genesis + 56);
        assert_eq!(c1.find_commitment(&e1), Some(genesis + 20));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r31_different_bytes_twice_30s_apart_wipes_and_outage_never_confirms() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r31-diff-twice");
        let path = cache_path(&dir, &d.name, &pda);

        let e_old = [0x45u8; 32];
        let mut b20_old = vec![0x04; 8];
        b20_old.extend_from_slice(&pda);
        b20_old.extend_from_slice(&e_old);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20_old);
        let mut state = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        let old_file_bytes = std::fs::read(&path).unwrap();

        // New chain has different bytes at genesis + 20 and tip = genesis + 30.
        rpc.blocks.lock().unwrap().insert(genesis + 20, vec![0x77, 0x88, 0x99]);
        *rpc.tip.lock().unwrap() = genesis + 30;
        rpc.ranges.lock().unwrap().clear();

        // Probe 1 at t = 0: suspected reset, cache kept, 0 backups.
        let SyncOutcome::Reading(p1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on first different-bytes read");
        };
        assert_eq!(p1.next_block, genesis + 50);
        assert_ne!(p1.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());

        // At t = 30 s, an outage hits the second probe -> treated as outage, NEVER confirms reset!
        clock.advance_s(30);
        rpc.next_range_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "getBlockRange",
            503,
            None,
            "<html>503</html>",
        )));
        let SyncOutcome::Reading(p_outage) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on outage during second probe");
        };
        assert_eq!(p_outage.next_block, genesis + 50, "outage during 2nd probe must NOT wipe cache");
        assert_ne!(p_outage.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());
        assert!(suspected_reset_for_test(&dir, &path).is_some(), "suspicion stays armed through outage");

        // At t = 60 s (next paced probe), RPC returns different bytes again -> confirmed reset!
        clock.advance_s(30);
        let SyncOutcome::Reading(p2) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading with restart note on second agreeing different-bytes read");
        };
        assert_eq!(p2.next_block, genesis);
        assert_eq!(p2.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_file_bytes);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r31_lagging_probes_are_paced_to_at_most_once_per_30s() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let dep_a = v5_dep();
        let mut dep_b = v5_dep();
        dep_b.name = "bridge-test-network-v5-peer".to_owned();
        let genesis = genesis_block(&dep_a);
        let bridge = util::lez_account(&dep_a.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r31-pace-lagging");

        let mut b20 = vec![0x05; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&[0x56u8; 32]);

        let rpc_a = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc_a.blocks.lock().unwrap().insert(genesis + 20, b20.clone());
        let mut state_a = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a, 5_000, &mut state_a).unwrap() else {
            panic!("expected initial Done for dep_a");
        };

        let rpc_b = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc_b.blocks.lock().unwrap().insert(genesis + 20, b20);
        let mut state_b = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc_b.as_ref(), rpc_b.clone(), &dir, &dep_b, 5_000, &mut state_b).unwrap() else {
            panic!("expected initial Done for dep_b");
        };

        // Lag both RPCs and poll status() for dep_a every 2 s for 64 s (33 polls).
        rpc_a.ranges.lock().unwrap().clear();
        rpc_b.ranges.lock().unwrap().clear();
        *rpc_a.tip.lock().unwrap() = genesis + 30;
        *rpc_b.tip.lock().unwrap() = genesis + 30;

        for step in 0..=32u64 {
            let st = status(rpc_a.as_ref(), rpc_a.clone(), &dir, &dep_a).unwrap();
            assert_eq!(st.state, "reading");
            assert_eq!(st.progress.next_block, genesis + 50);

            let elapsed_s = step * 2;
            let expected_probes = (elapsed_s / 30) as usize + 1;
            assert_eq!(
                rpc_a.ranges.lock().unwrap().len(),
                expected_probes,
                "at t={elapsed_s}s expected {expected_probes} probe(s)"
            );

            // At t = 4 s (while dep_a is paced), dep_b has its own independent per-deployment pacing.
            if elapsed_s == 4 {
                let st_b = status(rpc_b.as_ref(), rpc_b.clone(), &dir, &dep_b).unwrap();
                assert_eq!(st_b.state, "reading");
                assert_eq!(rpc_b.ranges.lock().unwrap().len(), 1);
            }
            clock.advance_s(2);
        }
        assert_eq!(rpc_a.ranges.lock().unwrap().len(), 3, "33 polls over 64 s => exactly 3 probes (0s, 30s, 60s)");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r31_first_sync_check_follows_same_two_read_rule() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r31-first-sync-two-read");
        let path = cache_path(&dir, &d.name, &pda);

        let e_old = [0x67u8; 32];
        let mut b20 = vec![0x06; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&e_old);

        // Process 1: syncs blocks genesis..genesis+50.
        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20);
        let mut state = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };

        // Part A: Process 2 starts with taller tip (genesis + 80); first-sync probe gets `[]`,
        // then 30 s later gets the right bytes -> NO wipe, syncs genesis+50..=80 cleanly.
        *rpc.tip.lock().unwrap() = genesis + 80;
        reset_process_check_for_test(&dir, &path);
        rpc.ranges.lock().unwrap().clear();
        rpc.next_range_replies.lock().unwrap().push_back(Ok(Value::Array(Vec::new())));

        let SyncOutcome::Reading(p1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on first-sync suspected reset");
        };
        assert_eq!(p1.next_block, genesis + 50, "first-sync empty reply must NOT wipe cache");
        assert_ne!(p1.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 20, genesis + 20)]);

        // Polling status() within 30 s must stay "reading" (never falsely report "done") and make 0 probes.
        clock.advance_s(15);
        let st_mid = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_mid.state, "reading");
        assert_eq!(st_mid.progress.next_block, genesis + 50);
        assert_eq!(rpc.ranges.lock().unwrap().len(), 1);

        // At 30 s: second read gets the right bytes -> clears suspicion, syncs ONLY genesis+50..=80!
        clock.advance_s(15);
        let SyncOutcome::Done(c_ok) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done once first-sync suspicion clears");
        };
        assert_eq!(c_ok.next_block, genesis + 81);
        assert_eq!(c_ok.find_commitment(&e_old), Some(genesis + 20));
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(
            *rpc.ranges.lock().unwrap(),
            vec![
                (genesis + 20, genesis + 20),
                (genesis + 20, genesis + 20),
                (genesis + 50 - HEAD_REREAD_BLOCKS, genesis + 80),
            ]
        );

        // Part B: Process 3 starts with taller tip (genesis + 120) and genuinely different bytes at genesis + 20.
        let old_bytes_p3 = std::fs::read(&path).unwrap();
        rpc.blocks.lock().unwrap().insert(genesis + 20, vec![0xba, 0xd0]);
        *rpc.tip.lock().unwrap() = genesis + 120;
        reset_process_check_for_test(&dir, &path);
        rpc.ranges.lock().unwrap().clear();

        // First-sync probe 1 at t = 30 s -> suspected reset only, cache kept.
        let SyncOutcome::Reading(p_sus) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on first-sync mismatch #1");
        };
        assert_eq!(p_sus.next_block, genesis + 81);
        assert_ne!(p_sus.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());

        // At +29 s -> still paced, no wipe.
        clock.advance_s(29);
        let SyncOutcome::Reading(p_wait) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading while paced");
        };
        assert_eq!(p_wait.next_block, genesis + 81);
        assert_eq!(rpc.ranges.lock().unwrap().len(), 1);
        assert!(reset_backups_beside(&path).is_empty());

        // At +30 s -> second agreeing read confirms reset, wipes cache, keeps backup, shows note!
        clock.advance_s(1);
        let SyncOutcome::Reading(p_wipe) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading with restart note on first-sync mismatch #2");
        };
        assert_eq!(p_wipe.next_block, genesis);
        assert_eq!(p_wipe.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(rpc.ranges.lock().unwrap().len(), 2);
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_bytes_p3);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r33_null_block_entry_is_treated_as_missing_block_under_two_read_rule() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r33-null-block-entry");
        let path = cache_path(&dir, &d.name, &pda);

        let e1 = [0x91u8; 32];
        let mut b20 = vec![0x07; 8];
        b20.extend_from_slice(&pda);
        b20.extend_from_slice(&e1);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        rpc.blocks.lock().unwrap().insert(genesis + 20, b20);
        let mut state = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        let old_file_bytes = std::fs::read(&path).unwrap();

        // 1. `[null]` for cached block genesis + 20 is classified as `ResetEvidence::NullBlock`
        //    (missing block), NOT `DifferentBytes`, and does NOT wipe on a single read.
        rpc.ranges.lock().unwrap().clear();
        *rpc.tip.lock().unwrap() = genesis + 30;
        rpc.next_range_replies.lock().unwrap().push_back(Ok(json!([null])));

        let st1 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st1.state, "reading");
        assert_eq!(st1.progress.next_block, genesis + 50);
        assert_ne!(st1.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(
            suspected_reset_for_test(&dir, &path),
            Some(SuspectedReset {
                probe_block: genesis + 20,
                seen: ResetEvidence::NullBlock,
                at_ms: 1_700_000_000_000,
            }),
            "[null] must be treated as ResetEvidence::NullBlock, never DifferentBytes"
        );

        // 2. Right bytes 30 s later clear suspicion with zero wipes.
        clock.advance_s(30);
        let st_ok = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_ok.state, "reading");
        assert_eq!(st_ok.progress.next_block, genesis + 50);
        assert_eq!(suspected_reset_for_test(&dir, &path), None);
        assert!(reset_backups_beside(&path).is_empty());

        // 3. Two `[null]` replies 30 s apart confirm reset under Round 31's two-read rule.
        clock.advance_s(30);
        rpc.next_range_replies.lock().unwrap().push_back(Ok(json!([null])));
        rpc.next_range_replies.lock().unwrap().push_back(Ok(json!([null])));

        let st_sus = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_sus.state, "reading");
        assert_eq!(st_sus.progress.next_block, genesis + 50);
        assert!(reset_backups_beside(&path).is_empty());
        assert_eq!(
            suspected_reset_for_test(&dir, &path).map(|s| s.seen),
            Some(ResetEvidence::NullBlock)
        );

        clock.advance_s(30);
        let st_wipe = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
        assert_eq!(st_wipe.state, "reading");
        assert_eq!(st_wipe.progress.next_block, genesis);
        assert_eq!(st_wipe.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_file_bytes);

        // 4. Legacy v1 cache without `genesis_hash` and without cached bridge blocks: `[null]`
        //    must STILL be `ResetEvidence::NullBlock`, never falsely `SameChain` via empty bytes.
        let mut legacy = BlockCache::empty(&d.name, pda, genesis);
        legacy.next_block = genesis + 40;
        assert_eq!(legacy.genesis_hash, None);
        rpc.next_range_replies.lock().unwrap().push_back(Ok(json!([null])));
        match probe_chain_reset(rpc.as_ref(), &legacy, genesis + 30) {
            ResetProbe::Suspected {
                probe_block,
                seen: ResetEvidence::NullBlock,
                ..
            } => assert_eq!(probe_block, genesis),
            ResetProbe::SameChain => panic!("legacy v1 cache must NOT read [null] as SameChain"),
            ResetProbe::Suspected { seen, .. } => panic!("expected NullBlock, got {seen:?}"),
            ResetProbe::NoFinalizedCandidate(_) => panic!("expected NullBlock, got NoFinalizedCandidate"),
            ResetProbe::Outage(p) => panic!("expected NullBlock, got Outage({p:?})"),
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r33_reset_probe_uses_only_finalized_blocks_when_chain_reports_finality() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let dir = tmp_dir("r33-finalized-probe");
        let path = cache_path(&dir, &d.name, &pda);

        let e10 = [0xa1u8; 32];
        let mut b10 = vec![0x10; 8];
        b10.extend_from_slice(&pda);
        b10.extend_from_slice(&e10);

        let e40 = [0xa4u8; 32];
        let mut b40 = vec![0x40; 8];
        b40.extend_from_slice(&pda);
        b40.extend_from_slice(&e40);

        let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
        *rpc.finalized.lock().unwrap() = Some(genesis + 25);
        rpc.blocks.lock().unwrap().insert(genesis, vec![0xde, 0xad, 0x01, 0x02]);
        rpc.blocks.lock().unwrap().insert(genesis + 10, b10.clone());
        rpc.blocks.lock().unwrap().insert(genesis + 40, b40.clone());

        let mut state = SyncState::default();
        let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected initial Done");
        };
        assert_eq!(c0.next_block, genesis + 50);
        assert_eq!(c0.blocks.len(), 2);

        // Part A: Unfinalized block `genesis + 40` (> finalized `genesis + 25`) changes on the
        // chain (e.g. soft reorg). First-sync probe MUST pick finalized `genesis + 10`, NEVER
        // unfinalized `genesis + 40`, and keep the cache intact.
        rpc.blocks.lock().unwrap().insert(genesis + 40, vec![0xff, 0xee, 0xdd]);
        *rpc.tip.lock().unwrap() = genesis + 55;
        reset_process_check_for_test(&dir, &path);
        rpc.ranges.lock().unwrap().clear();

        let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Done when finalized block genesis + 10 still matches");
        };
        assert_eq!(c1.next_block, genesis + 56);
        assert_eq!(
            c1.find_commitment(&e40),
            None,
            "replaced unfinalized block genesis + 40 must no longer be cached after head re-read"
        );
        assert_eq!(
            c1.find_commitment(&e10),
            Some(genesis + 10),
            "finalized block genesis + 10 must remain cached"
        );
        assert_eq!(
            rpc.ranges.lock().unwrap().first().copied(),
            Some((genesis + 10, genesis + 10)),
            "must probe finalized block genesis + 10, never unfinalized genesis + 40: {:?}",
            *rpc.ranges.lock().unwrap()
        );
        assert!(reset_backups_beside(&path).is_empty());

        // Part B: When the only cached bridge block (`genesis + 40`) is above `finalized`
        // (`genesis + 5`), the probe falls back to finalized `genesis`, NEVER `genesis + 40`.
        let mut only_unfinalized = BlockCache::empty(&d.name, pda, genesis);
        only_unfinalized.next_block = genesis + 50;
        only_unfinalized.genesis_hash = Some(util::sha256(&[&[0xde, 0xad, 0x01, 0x02]]));
        only_unfinalized.record_block(genesis + 40, b40.clone());
        *rpc.finalized.lock().unwrap() = Some(genesis + 5);
        rpc.ranges.lock().unwrap().clear();
        assert!(
            matches!(probe_chain_reset(rpc.as_ref(), &only_unfinalized, genesis + 45), ResetProbe::SameChain),
            "must verify finalized genesis rather than differing unfinalized genesis + 40"
        );
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis, genesis)]);

        // Part C: When `finalized < genesis` while `tip >= genesis`, not even `genesis` is
        // finalized yet. Even if both `genesis` and `genesis + 40` differ, NO block is probed
        // and NO suspicion or wipe occurs.
        *rpc.finalized.lock().unwrap() = Some(genesis.saturating_sub(5));
        rpc.blocks.lock().unwrap().insert(genesis, vec![0x00, 0x00, 0x00]);
        rpc.ranges.lock().unwrap().clear();
        assert!(
            matches!(
                probe_chain_reset(rpc.as_ref(), &only_unfinalized, genesis + 45),
                ResetProbe::NoFinalizedCandidate(_)
            ),
            "must not probe unfinalized blocks when finalized < genesis <= tip"
        );
        assert!(rpc.ranges.lock().unwrap().is_empty(), "must not call getBlockRange when no block is finalized");

        // Part D: Transient outage on `getLastFinalizedBlockId` is treated as an outage, NEVER
        // silently dropping finality protection to probe unfinalized blocks.
        *rpc.finalized.lock().unwrap() = Some(genesis + 25);
        rpc.blocks.lock().unwrap().insert(genesis, vec![0xde, 0xad, 0x01, 0x02]);
        rpc.next_finalized_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "getLastFinalizedBlockId",
            503,
            None,
            "<html>503</html>",
        )));
        reset_process_check_for_test(&dir, &path);
        rpc.ranges.lock().unwrap().clear();
        let SyncOutcome::Reading(p_out) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading when getLastFinalizedBlockId hits 503");
        };
        assert_eq!(p_out.next_block, genesis + 56);
        assert!(rpc.ranges.lock().unwrap().is_empty(), "must not fall back to unfinalized probe on 503");
        assert!(reset_backups_beside(&path).is_empty());

        // Part E: Once a genuinely finalized block (`genesis + 10 <= finalized`) differs on two
        // reads 30 s apart, reset IS confirmed with backup and note.
        let old_bytes = std::fs::read(&path).unwrap();
        rpc.blocks.lock().unwrap().insert(genesis + 10, vec![0xba, 0xd1]);
        reset_process_check_for_test(&dir, &path);
        rpc.ranges.lock().unwrap().clear();

        let SyncOutcome::Reading(p1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading on first finalized mismatch");
        };
        assert_eq!(p1.next_block, genesis + 56);
        assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis + 10, genesis + 10)]);
        assert!(reset_backups_beside(&path).is_empty());

        clock.advance_s(30);
        let SyncOutcome::Reading(p2) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
            panic!("expected Reading with restart note on second finalized mismatch");
        };
        assert_eq!(p2.next_block, genesis);
        assert_eq!(p2.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(
            *rpc.ranges.lock().unwrap(),
            vec![(genesis + 10, genesis + 10), (genesis + 10, genesis + 10)]
        );
        let backups = reset_backups_beside(&path);
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), old_bytes);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn r35_item7_parse_range_response_treats_null_as_missing_block_and_never_moves_past_it() {
        let pda = [0x77u8; 32];
        // 1. [null] -> PartialErr with read_count = 0 (never Full!).
        match parse_range_response(100, 100, &json!([null]), &pda) {
            RangeOutcome::PartialErr { read_count, bridge_blocks, .. } => {
                assert_eq!(read_count, 0, "null block 100 must not be counted as read");
                assert!(bridge_blocks.is_empty());
            }
            other => panic!("expected PartialErr for [null], got {other:?}"),
        }
        // 2. [blk100, null, blk102] -> PartialErr with read_count = 1 (stops before null 101).
        match parse_range_response(100, 102, &json!([pda.to_vec(), null, pda.to_vec()]), &pda) {
            RangeOutcome::PartialErr { read_count, bridge_blocks, .. } => {
                assert_eq!(read_count, 1, "must keep blk100 and stop before null blk101");
                assert_eq!(bridge_blocks.len(), 1);
                assert_eq!(bridge_blocks[0].block, 100);
            }
            other => panic!("expected PartialErr before null block, got {other:?}"),
        }
    }

    #[test]
    fn r35_item8_finalized_403_and_method_not_found_cached_and_stuck_or_zero_falls_back() {
        wallet::stand_in::reset();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);

        // 1. HTTP 403 from RPC proxy: remembered per endpoint, stops asking after 1 call!
        let rpc_403 = Arc::new(ProbeTestLez::new(genesis + 20));
        rpc_403.blocks.lock().unwrap().insert(genesis, vec![0xaa, 0xbb]);
        rpc_403.next_finalized_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
            "https://proxy.example/",
            "getLastFinalizedBlockId",
            403,
            None,
            r#"{"error":{"message":"method not allowed"}}"#,
        )));
        let mut cache_403 = BlockCache::empty(&d.name, pda, genesis);
        cache_403.next_block = genesis + 21;
        cache_403.genesis_hash = Some(util::sha256(&[&[0xaa, 0xbb]]));
        assert!(matches!(probe_chain_reset(rpc_403.as_ref(), &cache_403, genesis + 20), ResetProbe::SameChain));
        assert_eq!(rpc_403.finalized_calls.load(Ordering::SeqCst), 1);
        // Second and third probes against same endpoint MUST make 0 calls to getLastFinalizedBlockId!
        assert!(matches!(probe_chain_reset(rpc_403.as_ref(), &cache_403, genesis + 20), ResetProbe::SameChain));
        assert!(matches!(probe_chain_reset(rpc_403.as_ref(), &cache_403, genesis + 20), ResetProbe::SameChain));
        assert_eq!(
            rpc_403.finalized_calls.load(Ordering::SeqCst),
            1,
            "HTTP 403 must be remembered per endpoint without wasted calls"
        );

        // 2. JSON-RPC method-not-found: remembered per endpoint, stops asking after 1 call!
        let rpc_mnf = Arc::new(ProbeTestLez::new(genesis + 20));
        rpc_mnf.blocks.lock().unwrap().insert(genesis, vec![0xaa, 0xbb]);
        assert!(matches!(probe_chain_reset(rpc_mnf.as_ref(), &cache_403, genesis + 20), ResetProbe::SameChain));
        assert!(matches!(probe_chain_reset(rpc_mnf.as_ref(), &cache_403, genesis + 20), ResetProbe::SameChain));
        assert_eq!(
            rpc_mnf.finalized_calls.load(Ordering::SeqCst),
            1,
            "method-not-found must be remembered per endpoint without wasted calls"
        );

        // 3. Finalized height == 0 on a genuinely reset chain: falls back to two-read rule
        //    and confirms reset after 2 reads 30 s apart (does NOT wait forever)!
        let dir_zero = tmp_dir("r35-fin-zero");
        let path_zero = cache_path(&dir_zero, &d.name, &pda);
        let rpc_zero = Arc::new(ProbeTestLez::new(genesis + 30));
        *rpc_zero.finalized.lock().unwrap() = Some(0);
        rpc_zero.blocks.lock().unwrap().insert(genesis, vec![0x11, 0x22]);
        let mut st_zero = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc_zero.as_ref(), rpc_zero.clone(), &dir_zero, &d, 5_000, &mut st_zero).unwrap() else {
            panic!("expected initial Done");
        };
        // Chain resets (genesis bytes differ, tip < next_block) while finalized stays 0!
        rpc_zero.blocks.lock().unwrap().insert(genesis, vec![0x99, 0x88]);
        *rpc_zero.tip.lock().unwrap() = genesis + 5;
        let SyncOutcome::Reading(z1) = sync_foreground(rpc_zero.as_ref(), rpc_zero.clone(), &dir_zero, &d, 5_000, &mut st_zero).unwrap() else {
            panic!("expected first suspicion Reading");
        };
        assert_eq!(z1.next_block, genesis + 31);
        clock.advance_s(30);
        let SyncOutcome::Reading(z2) = sync_foreground(rpc_zero.as_ref(), rpc_zero.clone(), &dir_zero, &d, 5_000, &mut st_zero).unwrap() else {
            panic!("expected confirmed reset when finalized=0 falls back to two-read rule");
        };
        assert_eq!(z2.next_block, genesis, "finalized=0 must fall back to two-read rule and reset: {z2:?}");
        assert_eq!(z2.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(reset_backups_beside(&path_zero).len(), 1);
        let _ = std::fs::remove_dir_all(dir_zero);

        // 4. Stuck non-zero finalized height (< genesis) on a genuinely reset chain: waits one
        //    30 s interval, sees finality is stuck, falls back to two-read rule, and confirms reset!
        let dir_stuck = tmp_dir("r35-fin-stuck");
        let path_stuck = cache_path(&dir_stuck, &d.name, &pda);
        let rpc_stuck = Arc::new(ProbeTestLez::new(genesis + 30));
        *rpc_stuck.finalized.lock().unwrap() = Some(genesis + 25);
        rpc_stuck.blocks.lock().unwrap().insert(genesis, vec![0x33, 0x44]);
        let mut st_stuck = SyncState::default();
        let SyncOutcome::Done(_) = sync_foreground(rpc_stuck.as_ref(), rpc_stuck.clone(), &dir_stuck, &d, 5_000, &mut st_stuck).unwrap() else {
            panic!("expected initial Done");
        };
        // Chain resets while finalized stays stuck at `genesis - 5`!
        rpc_stuck.blocks.lock().unwrap().insert(genesis, vec![0x77, 0x66]);
        *rpc_stuck.tip.lock().unwrap() = genesis + 5;
        *rpc_stuck.finalized.lock().unwrap() = Some(genesis.saturating_sub(5));

        // Probe 1: observes NoFinalizedCandidate (waits 30 s to see if finality moves).
        let SyncOutcome::Reading(s1) = sync_foreground(rpc_stuck.as_ref(), rpc_stuck.clone(), &dir_stuck, &d, 5_000, &mut st_stuck).unwrap() else {
            panic!("expected Reading");
        };
        assert_eq!(s1.next_block, genesis + 31);

        // Probe 2 (30 s later): finalized STILL stuck at genesis - 5 -> falls back to two-read
        // rule (records first mismatch suspicion).
        clock.advance_s(30);
        let SyncOutcome::Reading(s2) = sync_foreground(rpc_stuck.as_ref(), rpc_stuck.clone(), &dir_stuck, &d, 5_000, &mut st_stuck).unwrap() else {
            panic!("expected Reading on first two-read fallback probe");
        };
        assert_eq!(s2.next_block, genesis + 31);

        // Probe 3 (30 s later): second agreeing mismatch -> confirms reset!
        clock.advance_s(30);
        let SyncOutcome::Reading(s3) = sync_foreground(rpc_stuck.as_ref(), rpc_stuck.clone(), &dir_stuck, &d, 5_000, &mut st_stuck).unwrap() else {
            panic!("expected confirmed reset after stuck finality falls back to two-read rule");
        };
        assert_eq!(s3.next_block, genesis, "stuck finalized height must fall back to two-read rule and reset: {s3:?}");
        assert_eq!(s3.note().as_deref(), Some(CHAIN_RESTARTED_NOTE));
        assert_eq!(reset_backups_beside(&path_stuck).len(), 1);
        let _ = std::fs::remove_dir_all(dir_stuck);
    }

    #[test]
    fn find_commitments_matches_many_in_one_pass_returning_latest_block() {
        let pda = [0x11u8; 32];
        let mut cache = BlockCache::empty("test", pda, 1);
        let e1 = [0xaa; 32];
        let e2 = [0xbb; 32];
        let e3 = [0xcc; 32];
        let absent = [0xdd; 32];
        // Block 10 contains e1; block 20 contains e1 (again) and e2; block 30 contains e3.
        let mut b10 = vec![0u8; 8];
        b10.extend_from_slice(&e1);
        b10.extend_from_slice(&[1, 2, 3]);
        let mut b20 = vec![9u8; 4];
        b20.extend_from_slice(&e1);
        b20.extend_from_slice(&e2);
        let mut b30 = vec![5u8; 1];
        b30.extend_from_slice(&e3);
        cache.record_block(10, b10);
        cache.record_block(20, b20);
        cache.record_block(30, b30);
        cache.record_block(35, vec![0u8; 10]); // shorter than 32 bytes

        assert!(cache.find_commitments(&[]).is_empty());
        let hits = cache.find_commitments(&[e1, e2, e3, absent, e2]);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits.get(&e1), Some(&20), "must return latest block for e1");
        assert_eq!(hits.get(&e2), Some(&20));
        assert_eq!(hits.get(&e3), Some(&30));
        assert_eq!(hits.get(&absent), None);
        assert_eq!(cache.find_commitment(&e1), Some(20), "find_commitment must return latest block for e1");
        assert_eq!(cache.find_commitment(&absent), None);

        let empty = BlockCache::empty("test", pda, 1);
        assert!(empty.find_commitments(&[e1]).is_empty());
    }

    struct ByteLimitedLez {
        tip: u64,
        max_bytes: usize,
        blocks: HashMap<u64, Vec<u8>>,
        default_bytes: Vec<u8>,
        calls: Mutex<Vec<(u64, u64)>>,
        too_large_errors: AtomicUsize,
    }

    impl ByteLimitedLez {
        fn new(tip: u64, max_bytes: usize, default_bytes: Vec<u8>) -> Self {
            ByteLimitedLez {
                tip,
                max_bytes,
                blocks: HashMap::new(),
                default_bytes,
                calls: Mutex::new(Vec::new()),
                too_large_errors: AtomicUsize::new(0),
            }
        }

        fn call_range(&self, a: u64, b: u64) -> Result<Value, Problem> {
            self.calls.lock().unwrap().push((a, b));
            let mut total = 0usize;
            let mut out = Vec::new();
            for h in a..=b {
                let bytes = self.blocks.get(&h).unwrap_or(&self.default_bytes);
                total += bytes.len();
                if total > self.max_bytes {
                    self.too_large_errors.fetch_add(1, Ordering::SeqCst);
                    let v = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": {
                            "code": -32008,
                            "message": "Response is too big",
                            "data": format!("Exceeded max limit of {}", self.max_bytes)
                        }
                    });
                    return lez::rpc_response_result("https://testnet.lez.logos.co", "getBlockRange", v);
                }
                out.push(Value::from(bytes.iter().map(|&x| json!(x)).collect::<Vec<_>>()));
            }
            Ok(Value::from(out))
        }
    }

    impl LezRpc for ByteLimitedLez {
        fn describe(&self) -> String {
            "https://testnet.lez.logos.co".into()
        }

        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            match method {
                "getLastBlockId" => Ok(json!(self.tip)),
                "getLastFinalizedBlockId" => {
                    let v = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}});
                    lez::rpc_response_result(&self.describe(), method, v)
                }
                "getBlockRange" => {
                    let a = params[0].as_u64().unwrap();
                    let b = params[1].as_u64().unwrap();
                    self.call_range(a, b)
                }
                other => Err(Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    #[test]
    fn r53_reply_too_large_halves_without_outage_and_keeps_ceiling_for_1000_blocks() {
        let pda = [0x11u8; 32];
        let e1 = [0xaa; 32];
        let e2 = [0xbb; 32];

        // Part A: One huge block (995 B, limit 1000 B) at block 50 among 1500 small (10 B) blocks.
        let mut rpc = ByteLimitedLez::new(1500, 1_000, vec![0x01; 10]);
        let mut huge = Vec::with_capacity(995);
        huge.extend_from_slice(&pda);
        huge.extend_from_slice(&e1);
        huge.resize(995, 0x22);
        rpc.blocks.insert(50, huge);
        let mut tail = Vec::new();
        tail.extend_from_slice(&pda);
        tail.extend_from_slice(&e2);
        rpc.blocks.insert(1450, tail);

        let mut cache = BlockCache::empty("test", pda, 1);
        let mut sched = WorkerScheduler::new(1, 1500, pda, 0);
        let mut now_ms = 0u64;
        let mut max_range_before_1100 = 0u64;
        let mut max_range_after_1100 = 0u64;
        loop {
            assert_eq!(sched.waiting_at(now_ms), None, "reply_too_large must never produce a waiting note");
            match sched.next_action(&cache, now_ms) {
                WorkerAction::Dispatch(a, b) => {
                    if a >= 100 && a <= 1099 {
                        max_range_before_1100 = max_range_before_1100.max(b - a + 1);
                    }
                    if a > 1100 {
                        max_range_after_1100 = max_range_after_1100.max(b - a + 1);
                    }
                    let res = rpc.call_range(a, b);
                    now_ms += 50; // fast reply (< 3 s)
                    sched.on_response(a, b, res, &mut cache, now_ms);
                    assert_eq!(sched.waiting_at(now_ms), None, "no backoff after reply_too_large");
                }
                WorkerAction::Wait(ms) => now_ms += ms,
                WorkerAction::Save => sched.mark_saved(now_ms),
                WorkerAction::Done => break,
                WorkerAction::Failed(err) => panic!("unexpected failure: {err}"),
                WorkerAction::WaitResult => panic!("no in-flight work left"),
            }
        }
        assert_eq!(cache.next_block, 1501);
        assert_eq!(cache.find_commitment(&e1), Some(50));
        assert_eq!(cache.find_commitment(&e2), Some(1450));
        assert!(
            max_range_before_1100 <= 50,
            "ceiling (100/2 = 50) must hold for 1000 blocks past failed range [1,100], saw {max_range_before_1100}"
        );
        assert_eq!(
            max_range_after_1100,
            lez::MAX_RANGE,
            "range_size must climb back to MAX_RANGE after moving 1000 blocks past failed range"
        );
        assert_eq!(
            sched.max_in_flight(now_ms),
            MAX_IN_FLIGHT,
            "reply_too_large must not pin single-flight"
        );
        let calls = rpc.calls.lock().unwrap().clone();
        assert!(calls.contains(&(50, 50)), "must halve down to single block 50");
        assert!(calls.len() <= 80, "expected bounded calls (<= 80) for 1500 blocks, got {}", calls.len());

        // Part B: Uniformly dense blocks (150 B each, limit 10_000 B -> 100 fails, 50 fits).
        // Must NOT fail again on every 5th reply during the next 1000 blocks.
        let rpc_dense = ByteLimitedLez::new(1050, 10_000, vec![0x03; 150]);
        let mut cache_d = BlockCache::empty("test", pda, 1);
        let mut sched_d = WorkerScheduler::new(1, 1050, pda, 0);
        let mut now_d = 0u64;
        loop {
            match sched_d.next_action(&cache_d, now_d) {
                WorkerAction::Dispatch(a, b) => {
                    let res = rpc_dense.call_range(a, b);
                    now_d += 50;
                    sched_d.on_response(a, b, res, &mut cache_d, now_d);
                }
                WorkerAction::Wait(ms) => now_d += ms,
                WorkerAction::Save => sched_d.mark_saved(now_d),
                WorkerAction::Done => break,
                WorkerAction::Failed(err) => panic!("unexpected failure on dense blocks: {err}"),
                WorkerAction::WaitResult => panic!("no in-flight work"),
            }
        }
        assert_eq!(cache_d.next_block, 1051);
        assert_eq!(
            rpc_dense.too_large_errors.load(Ordering::SeqCst),
            1,
            "ceiling must prevent repeated -32008 failures on every 5th reply over the next 1000 blocks"
        );

        // Part C: One single block larger than the limit ends the read with a plain message naming it.
        let mut rpc_big = ByteLimitedLez::new(10, 1_000, vec![0x01; 10]);
        rpc_big.blocks.insert(7, vec![0x99; 1_050]);
        let mut cache_b = BlockCache::empty("test", pda, 1);
        let mut sched_b = WorkerScheduler::new(1, 10, pda, 0);
        let mut now_b = 0u64;
        let err = loop {
            match sched_b.next_action(&cache_b, now_b) {
                WorkerAction::Dispatch(a, b) => {
                    let res = rpc_big.call_range(a, b);
                    now_b += 50;
                    sched_b.on_response(a, b, res, &mut cache_b, now_b);
                }
                WorkerAction::Wait(ms) => now_b += ms,
                WorkerAction::Save => sched_b.mark_saved(now_b),
                WorkerAction::Done => panic!("single oversized block must fail"),
                WorkerAction::Failed(msg) => break msg,
                WorkerAction::WaitResult => panic!("no in-flight work"),
            }
        };
        assert_eq!(cache_b.next_block, 7, "blocks 1..=6 before oversized block 7 must be kept");
        assert!(err.contains("7"), "error must name block 7: {err}");
        assert!(!crate::retry::has_raw_error_details(&err), "error must be plain: {err}");
    }

    #[test]
    fn r53_background_reader_and_foreground_top_up_read_through_32008_huge_block() {
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let e1 = [0x31u8; 32];
        let e2 = [0x32u8; 32];

        // 1. Background reader: tip = genesis + 550 (> BACKGROUND_THRESHOLD), huge block at genesis + 50.
        let dir_bg = tmp_dir("r53-bg-32008");
        let tip_bg = genesis + 550;
        let mut rpc_bg = ByteLimitedLez::new(tip_bg, 1_000, vec![0x01; 10]);
        let mut huge = Vec::with_capacity(995);
        huge.extend_from_slice(&pda);
        huge.extend_from_slice(&e1);
        huge.resize(995, 0x44);
        rpc_bg.blocks.insert(genesis + 50, huge.clone());
        let mut tail = Vec::new();
        tail.extend_from_slice(&pda);
        tail.extend_from_slice(&e2);
        rpc_bg.blocks.insert(tip_bg - 5, tail.clone());
        let rpc_bg = Arc::new(rpc_bg);

        let st0 = status(rpc_bg.as_ref(), rpc_bg.clone(), &dir_bg, &d).unwrap();
        assert_eq!(st0.state, "reading");
        assert_eq!(st0.progress.waiting, None);
        assert_eq!(st0.note(), None);

        let deadline = Instant::now() + Duration::from_secs(45);
        let st_done = loop {
            let st = status(rpc_bg.as_ref(), rpc_bg.clone(), &dir_bg, &d).unwrap();
            assert_ne!(st.state, "error", "background reader must not error on -32008: {st:?}");
            assert_eq!(st.progress.waiting, None, "must not show waiting state on -32008: {st:?}");
            assert_eq!(st.note(), None, "must not show waiting note on -32008: {st:?}");
            if st.state == "done" {
                break st;
            }
            assert!(Instant::now() < deadline, "timed out waiting for background reader: {st:?}");
            std::thread::sleep(Duration::from_millis(25));
        };
        assert_eq!(st_done.progress.next_block, tip_bg + 1);
        let path_bg = cache_path(&dir_bg, &d.name, &pda);
        let loaded_bg = BlockCache::load(&path_bg, &d.name, pda, genesis);
        assert_eq!(loaded_bg.next_block, tip_bg + 1);
        assert_eq!(loaded_bg.find_commitment(&e1), Some(genesis + 50));
        assert_eq!(loaded_bg.find_commitment(&e2), Some(tip_bg - 5));
        let bg_calls = rpc_bg.calls.lock().unwrap().clone();
        assert!(bg_calls.contains(&(genesis + 50, genesis + 50)), "must halve down to single block");
        assert!(bg_calls.len() <= 60, "expected bounded calls (<= 60), got {}", bg_calls.len());
        let _ = std::fs::remove_dir_all(dir_bg);

        // 2. foreground_top_up: tip = genesis + 250 (<= BACKGROUND_THRESHOLD), huge block at genesis + 50.
        //    Must halve inside its budget with NO handover and NO waiting note.
        wallet::stand_in::reset();
        let dir_fg = tmp_dir("r53-fg-32008");
        let tip_fg = genesis + 250;
        let mut rpc_fg = ByteLimitedLez::new(tip_fg, 1_000, vec![0x01; 10]);
        rpc_fg.blocks.insert(genesis + 50, huge);
        rpc_fg.blocks.insert(tip_fg - 5, tail);
        let rpc_fg = Arc::new(rpc_fg);

        let mut fg_state = SyncState {
            last_range_ms: None,
            budget_override_ms: Some(60_000),
        };
        let fg_out = sync_foreground(
            rpc_fg.as_ref(),
            rpc_fg.clone(),
            &dir_fg,
            &d,
            60_000,
            &mut fg_state,
        )
        .expect("foreground_top_up must succeed on -32008");
        match fg_out {
            SyncOutcome::Done(cache) => {
                assert_eq!(cache.next_block, tip_fg + 1);
                assert_eq!(cache.find_commitment(&e1), Some(genesis + 50));
                assert_eq!(cache.find_commitment(&e2), Some(tip_fg - 5));
            }
            SyncOutcome::Reading(p) => {
                panic!("foreground_top_up must finish inside its budget without handover, got {p:?}");
            }
        }
        let fg_calls = rpc_fg.calls.lock().unwrap().clone();
        assert!(fg_calls.contains(&(genesis + 50, genesis + 50)), "fg must halve down to single block");
        assert!(fg_calls.len() <= 50, "expected bounded fg calls (<= 50), got {}", fg_calls.len());
        let _ = std::fs::remove_dir_all(dir_fg);

        // 3. foreground_top_up: single block exceeding the limit fails plainly naming the block (no handover).
        wallet::stand_in::reset();
        let dir_fg_big = tmp_dir("r53-fg-single-big");
        let tip_big = genesis + 10;
        let mut rpc_fg_big = ByteLimitedLez::new(tip_big, 1_000, vec![0x01; 10]);
        rpc_fg_big.blocks.insert(genesis + 6, vec![0x77; 1_050]);
        let rpc_fg_big = Arc::new(rpc_fg_big);
        let mut fg_state2 = SyncState {
            last_range_ms: None,
            budget_override_ms: Some(60_000),
        };
        let err = sync_foreground(
            rpc_fg_big.as_ref(),
            rpc_fg_big.clone(),
            &dir_fg_big,
            &d,
            60_000,
            &mut fg_state2,
        )
        .unwrap_err();
        assert_eq!(err.code, "reply_too_large", "{err:?}");
        assert!(err.message.contains(&(genesis + 6).to_string()), "error must name block {}: {}", genesis + 6, err.message);
        assert!(!crate::retry::has_raw_error_details(&err.message), "error must be plain: {}", err.message);
        let _ = std::fs::remove_dir_all(dir_fg_big);
    }

    #[test]
    fn r53_head_reread_replaces_changed_head_blocks_in_foreground_and_background() {
        wallet::stand_in::reset();
        let d = v5_dep();
        let genesis = genesis_block(&d);
        let bridge = util::lez_account(&d.bridge_program).unwrap();
        let pda = lez::pda(&bridge, &lez::CONFIG_SEED);

        let make_bridge_block = |e: &[u8; 32]| {
            let mut b = vec![0x01; 8];
            b.extend_from_slice(&pda);
            b.extend_from_slice(e);
            b
        };

        // (a) An exit commitment in block N, then N is replaced and the commitment is in N+2:
        //     find_commitment gives N+2 (and costs no extra getBlockRange call).
        {
            let dir = tmp_dir("r53-reread-a");
            let path = cache_path(&dir, &d.name, &pda);
            let e = [0xa1u8; 32];
            let n = genesis + 48;
            let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
            rpc.blocks.lock().unwrap().insert(n, make_bridge_block(&e));
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.next_block, genesis + 50);
            assert_eq!(c0.find_commitment(&e), Some(n));

            // Replace block N (drop commitment) and move commitment to N+2; tip moves to N+3.
            rpc.blocks.lock().unwrap().insert(n, vec![0x02, 0x03]);
            rpc.blocks.lock().unwrap().insert(n + 2, make_bridge_block(&e));
            *rpc.tip.lock().unwrap() = n + 3;
            rpc.ranges.lock().unwrap().clear();

            let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected Done after head replacement");
            };
            assert_eq!(c1.next_block, n + 4);
            assert_eq!(c1.find_commitment(&e), Some(n + 2), "must see moved commitment at N+2");
            assert_eq!(
                *rpc.ranges.lock().unwrap(),
                vec![(genesis + 50 - 12, n + 3)],
                "must re-read last 12 blocks in the same single request"
            );
            assert!(reset_backups_beside(&path).is_empty(), "head re-read is not a chain reset");
            let _ = std::fs::remove_dir_all(dir);
        }

        // (b) Block N is replaced and the commitment is gone: find_commitment gives None.
        {
            let dir = tmp_dir("r53-reread-b");
            let e = [0xb2u8; 32];
            let n = genesis + 48;
            let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
            rpc.blocks.lock().unwrap().insert(n, make_bridge_block(&e));
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.find_commitment(&e), Some(n));

            rpc.blocks.lock().unwrap().insert(n, vec![0x04, 0x05]);
            *rpc.tip.lock().unwrap() = genesis + 52;
            let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected Done");
            };
            assert_eq!(c1.next_block, genesis + 53);
            assert_eq!(c1.find_commitment(&e), None, "stale commitment in replaced block N must be gone");
            let _ = std::fs::remove_dir_all(dir);
        }

        // (c) The read after the replacement fails: cache still has N and next_block never went backwards.
        {
            let dir = tmp_dir("r53-reread-c");
            let path = cache_path(&dir, &d.name, &pda);
            let e = [0xc3u8; 32];
            let n = genesis + 48;
            let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
            rpc.blocks.lock().unwrap().insert(n, make_bridge_block(&e));
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.find_commitment(&e), Some(n));

            // Block N is replaced on chain, tip advances, but the getBlockRange call fails (refused).
            rpc.blocks.lock().unwrap().insert(n, vec![0x06, 0x07]);
            *rpc.tip.lock().unwrap() = genesis + 52;
            rpc.next_range_replies
                .lock()
                .unwrap()
                .push_back(Err(Problem::new("refused", "temporary error".to_owned())));

            assert!(sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).is_err());
            let loaded = BlockCache::load(&path, &d.name, pda, genesis);
            assert_eq!(loaded.next_block, genesis + 50, "next_block must stay unchanged on failed read");
            assert_eq!(loaded.find_commitment(&e), Some(n), "failed read must leave cached block N intact");
            let _ = std::fs::remove_dir_all(dir);
        }

        // (d) A replacement 12 deep (block `next_block - 12`) is seen.
        {
            let dir = tmp_dir("r53-reread-d");
            let e_old = [0xd4u8; 32];
            let e_new = [0xd5u8; 32];
            let deep = genesis + 50 - 12; // 12 deep below next_block (genesis + 50)
            let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
            rpc.blocks.lock().unwrap().insert(deep, make_bridge_block(&e_old));
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.find_commitment(&e_old), Some(deep));

            rpc.blocks.lock().unwrap().insert(deep, make_bridge_block(&e_new));
            *rpc.tip.lock().unwrap() = genesis + 50;
            let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected Done");
            };
            assert_eq!(c1.find_commitment(&e_old), None, "old block 12 deep must be replaced");
            assert_eq!(c1.find_commitment(&e_new), Some(deep), "new block 12 deep must be seen");
            let _ = std::fs::remove_dir_all(dir);
        }

        // (e) Genesis + 3 blocks only: no underflow, re-read starts at genesis.
        {
            let dir = tmp_dir("r53-reread-e");
            let e_old = [0xe5u8; 32];
            let e_new = [0xe6u8; 32];
            let rpc = Arc::new(ProbeTestLez::new(genesis + 2)); // 3 blocks: genesis, genesis+1, genesis+2
            rpc.blocks.lock().unwrap().insert(genesis + 1, make_bridge_block(&e_old));
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.next_block, genesis + 3);
            assert_eq!(c0.find_commitment(&e_old), Some(genesis + 1));

            rpc.blocks.lock().unwrap().insert(genesis + 1, make_bridge_block(&e_new));
            *rpc.tip.lock().unwrap() = genesis + 4;
            rpc.ranges.lock().unwrap().clear();
            let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected Done");
            };
            assert_eq!(c1.next_block, genesis + 5);
            assert_eq!(c1.find_commitment(&e_old), None);
            assert_eq!(c1.find_commitment(&e_new), Some(genesis + 1));
            assert_eq!(*rpc.ranges.lock().unwrap(), vec![(genesis, genesis + 4)], "must clamp start at genesis");
            let _ = std::fs::remove_dir_all(dir);
        }

        // (f) Finalized height respected: never re-reads at or below finalized height.
        {
            let dir = tmp_dir("r53-reread-finalized");
            let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
            *rpc.finalized.lock().unwrap() = Some(genesis + 45);
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.next_block, genesis + 50);

            *rpc.tip.lock().unwrap() = genesis + 55;
            rpc.ranges.lock().unwrap().clear();
            let SyncOutcome::Done(c1) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected Done");
            };
            assert_eq!(c1.next_block, genesis + 56);
            assert_eq!(
                *rpc.ranges.lock().unwrap(),
                vec![(genesis + 46, genesis + 55)],
                "must not re-read at or below finalized block genesis + 45"
            );

            // When finalized >= next_block - 1, re-reads nothing below next_block.
            *rpc.finalized.lock().unwrap() = Some(genesis + 55);
            *rpc.tip.lock().unwrap() = genesis + 60;
            rpc.ranges.lock().unwrap().clear();
            let SyncOutcome::Done(c2) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected Done");
            };
            assert_eq!(c2.next_block, genesis + 61);
            assert_eq!(
                *rpc.ranges.lock().unwrap(),
                vec![(genesis + 56, genesis + 60)],
                "must not re-read finalized blocks when finalized covers cache head"
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        // (g) Background reader also re-reads the last HEAD_REREAD_BLOCKS on its first range
        //     when resuming an existing cache, without next_block ever going backwards.
        {
            let dir = tmp_dir("r53-reread-bg");
            let path = cache_path(&dir, &d.name, &pda);
            let e_old = [0xf1u8; 32];
            let e_new = [0xf2u8; 32];
            let n = genesis + 48;
            let rpc = Arc::new(ProbeTestLez::new(genesis + 49));
            rpc.blocks.lock().unwrap().insert(n, make_bridge_block(&e_old));
            let mut state = SyncState::default();
            let SyncOutcome::Done(c0) = sync_foreground(rpc.as_ref(), rpc.clone(), &dir, &d, 5_000, &mut state).unwrap() else {
                panic!("expected initial Done");
            };
            assert_eq!(c0.next_block, genesis + 50);
            assert_eq!(c0.find_commitment(&e_old), Some(n));

            // Replace block N with e_new and jump tip > BACKGROUND_THRESHOLD ahead so background reader runs.
            let new_tip = genesis + 50 + BACKGROUND_THRESHOLD + 20;
            rpc.blocks.lock().unwrap().insert(n, make_bridge_block(&e_new));
            *rpc.tip.lock().unwrap() = new_tip;
            rpc.ranges.lock().unwrap().clear();

            let st0 = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
            assert_eq!(st0.state, "reading");
            assert!(st0.progress.next_block >= genesis + 50, "next_block must never go backwards");

            let deadline = Instant::now() + Duration::from_secs(20);
            let st_done = loop {
                let st = status(rpc.as_ref(), rpc.clone(), &dir, &d).unwrap();
                assert_ne!(st.state, "error", "background reader failed: {st:?}");
                assert!(st.progress.next_block >= genesis + 50, "next_block must never go backwards: {st:?}");
                if st.state == "done" {
                    break st;
                }
                assert!(Instant::now() < deadline, "timed out waiting for background reader");
                std::thread::sleep(Duration::from_millis(25));
            };
            assert_eq!(st_done.progress.next_block, new_tip + 1);
            let loaded = BlockCache::load(&path, &d.name, pda, genesis);
            assert_eq!(loaded.find_commitment(&e_old), None, "background reader must drop replaced block N");
            assert_eq!(loaded.find_commitment(&e_new), Some(n), "background reader must record new block N");
            assert_eq!(
                rpc.ranges.lock().unwrap().first().copied(),
                Some((genesis + 50 - 12, genesis + 50 - 12 + lez::MAX_RANGE - 1)),
                "background reader's first range must start at next_block - HEAD_REREAD_BLOCKS"
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
