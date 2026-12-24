// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the follower does next, decided from the chain and Ethereum alone (no local state):
//! RFP-021 R4 (resume from the last verified state, which is the store on chain), R7 (catch up one
//! period at a time), R10 (a deferral that changes with every update), F10 (stop past the
//! weak-subjectivity bound), and the backoff R5 asks for. Plus the public-only rules of the
//! operator loop `public-demo/prove/lc-handoff.sh` (2026-12-21): the period gate (`MIN_SIGNERS`,
//! `PERIOD_MARGIN_HOURS`, no new Begin after a Finish over the cycle cap until the best update has
//! more signers) and the tiered weak-subjectivity alarm.

use crate::codec::{sha256, InstanceConfig, Store, SLOTS_PER_PERIOD};

/// What Ethereum says now: the newest finality update's signature slot and finalized slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finality {
    pub signature_slot: u64,
    pub finalized_slot: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A period update in two transactions, for this period: the store's own (its next committee
    /// is unknown) or the next one (catch-up, which rotates the committees).
    Period { period: u64 },
    /// A finality update (signed by the store's current committee, or by its next one), moving the
    /// store on from `after_slot` to at least `target_slot`.
    Finality { after_slot: u64, target_slot: u64 },
}

impl Step {
    /// The key a deferral is drawn for: a new key for every update. For a finality update it is the
    /// store slot it moves on from, not Ethereum's finalized slot: that changes every epoch (6.4 min),
    /// and a key that changed during the wait would restart the deferral and could starve it.
    pub fn target(&self) -> String {
        match self {
            Step::Period { period } => format!("period:{period}"),
            Step::Finality { after_slot, .. } => format!("finality-after:{after_slot}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to send now; look again at `until_ms` (or earlier on the next poll).
    Idle { why: String, until_ms: Option<u64> },
    Do(Step),
    /// Stop following: sending more would waste gas or cannot succeed.
    Stop { why: String },
}

#[derive(Debug, Clone)]
pub struct Policy {
    /// Send a finality update only once Ethereum's finality is this many seconds past the store's.
    pub finality_interval_s: u64,
    /// Stop when the payer's balance is under this (lc-handoff.sh `FLOOR`).
    pub balance_floor: u128,
    /// Stop this long before the weak-subjectivity deadline (an update sent later may land too late).
    pub ws_margin_s: u64,
    /// lc-handoff.sh `MIN_SIGNERS`: below this many signers a public period Finish may not fit the
    /// 10,000,000 cycle cap per transaction (458/512 did not on 2026-12-03, 474 did), so no Begin
    /// goes out until the period's last `period_margin_s`.
    pub min_signers: u16,
    /// lc-handoff.sh `PERIOD_MARGIN_HOURS` (6 h), in seconds.
    pub period_margin_s: u64,
    /// lc-handoff.sh `ALARM_WARN_HOURS`, `ALARM_PAGE_HOURS`, `ALARM_EMERGENCY_HOURS`, `PROOF_HOURS`:
    /// the weak-subjectivity alarm tiers, in hours before the deadline.
    pub alarm_hours: AlarmHours,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlarmHours {
    pub warn: u64,
    pub page: u64,
    pub emergency: u64,
    pub stop: u64,
}

impl Default for Policy {
    /// lc-handoff.sh's defaults.
    fn default() -> Self {
        Policy {
            finality_interval_s: 1800,
            balance_floor: 400_000_000,
            ws_margin_s: 3600,
            min_signers: 470,
            period_margin_s: 6 * 3600,
            alarm_hours: AlarmHours { warn: 96, page: 48, emergency: 18, stop: 6 },
        }
    }
}

pub fn decide(store: &Store, config: &InstanceConfig, eth: Finality, balance: u128, now_ms: u64, p: &Policy) -> Decision {
    if balance < p.balance_floor {
        return Decision::Stop { why: format!("payer balance {balance} is under the floor {}: fund the payer, then start again", p.balance_floor) };
    }
    if let Some(deadline) = config.ws_deadline_ms(store.slot) {
        if now_ms.saturating_add(p.ws_margin_s * 1000) >= deadline {
            return Decision::Stop {
                why: format!(
                    "RFP021-E04 checkpoint stale or invalid: the store (slot {}) reaches its weak-subjectivity bound at {} ms; this instance can no longer be advanced safely. Initialise a new instance from a fresh checkpoint (DESIGN.md §9.6) and point the follower at it",
                    store.slot, deadline
                ),
            };
        }
    }
    let period = store.period();
    let sig_period = eth.signature_slot / SLOTS_PER_PERIOD;
    if store.next_committee.is_none() {
        // The store's own period update proves its next committee (the first step of any handoff).
        return Decision::Do(Step::Period { period });
    }
    if sig_period > period + 1 {
        // Catch-up (R7): Ethereum is two or more periods ahead; the next period's update rotates.
        return Decision::Do(Step::Period { period: period + 1 });
    }
    finality_step(store, config, eth, p)
}

/// The finality part of [`decide`]: a finality update when Ethereum's finality is past the store
/// and the interval has passed (or it crosses into the next period), else when to look again.
/// Also used on its own while a period update waits at the gate (a finality update signed in the
/// store's own period is accepted while its next committee is unknown).
pub fn finality_step(store: &Store, config: &InstanceConfig, eth: Finality, p: &Policy) -> Decision {
    let period = store.period();
    if eth.finalized_slot <= store.slot {
        return Decision::Idle { why: format!("up to date: store slot {}, Ethereum finalized slot {}", store.slot, eth.finalized_slot), until_ms: None };
    }
    let crossing = eth.finalized_slot / SLOTS_PER_PERIOD > period;
    let due_slot = store.slot + p.finality_interval_s / config.seconds_per_slot.max(1);
    if crossing || eth.finalized_slot >= due_slot {
        return Decision::Do(Step::Finality { after_slot: store.slot, target_slot: eth.finalized_slot });
    }
    Decision::Idle {
        why: format!(
            "store slot {} is {} slots behind Ethereum's finalized {}; the next finality update is due at slot {due_slot}",
            store.slot,
            eth.finalized_slot - store.slot,
            eth.finalized_slot
        ),
        until_ms: config.slot_ms(due_slot),
    }
}

/// Whether a public period update for `period` may go out now (lc-handoff.sh, public only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    Go,
    /// Not now. `needs_look`: the period is over and nothing public can land (lc-handoff.sh's
    /// "NEEDS A LOOK": a private update, `attest update --kind period`).
    Wait { why: String, needs_look: bool },
}

/// The wall-clock time (ms) the sync-committee period `period` ends.
pub fn period_end_ms(config: &InstanceConfig, period: u64) -> Option<u64> {
    config.slot_ms(period.checked_add(1)?.checked_mul(SLOTS_PER_PERIOD)?)
}

fn hours(ms: i128) -> String {
    format!("{:.1}", ms as f64 / 3_600_000.0)
}

/// lc-handoff.sh's period gate. `best`: the signers of Ethereum's best update for the period (None:
/// the beacon API did not say). `capped_at`: the signers of an update of this period whose public
/// Finish was over the cycle cap (its job is closed). In order:
/// 1. after a Finish over the cap, no new Begin until the best update has more signers than that
///    one (an unknown count waits too); once the period is over that is a NEEDS A LOOK;
/// 2. below `min_signers`, wait for a better update until the period's last `period_margin_s`
///    (an unknown count does not wait);
/// 3. else go.
pub fn period_gate(period: u64, best: Option<u16>, capped_at: Option<u16>, now_ms: u64, config: &InstanceConfig, p: &Policy) -> Gate {
    let left_ms = period_end_ms(config, period).map_or(0, |e| i128::from(e) - i128::from(now_ms));
    let sg = best.map_or("?".to_owned(), |b| b.to_string());
    if let Some(c) = capped_at {
        if best.is_none_or(|b| b <= c) {
            return if left_ms > 0 {
                Gate::Wait {
                    why: format!("period {period}: Ethereum's best update has {sg}/512 signers, not more than the {c}/512 whose public Finish was over the cycle cap; waiting for a better one (the period ends in {} h)", hours(left_ms)),
                    needs_look: false,
                }
            } else {
                Gate::Wait {
                    why: format!("period {period}: over; its best update ({sg}/512 signers) does not fit a public Finish and there is no private path; NEEDS A LOOK (a private update, attest update --kind period)"),
                    needs_look: true,
                }
            };
        }
    }
    if let Some(b) = best {
        if b < p.min_signers && left_ms > i128::from(p.period_margin_s) * 1000 {
            return Gate::Wait {
                why: format!(
                    "period {period}: waiting for an update with more signers ({b}/512, under {}; a public Finish fits from about 462); sent anyway in the period's last {} h (it ends in {} h)",
                    p.min_signers,
                    p.period_margin_s / 3600,
                    hours(left_ms)
                ),
                needs_look: false,
            };
        }
    }
    Gate::Go
}

/// lc-handoff.sh `alarm_level`: `ok`, `warn`, `page`, `emergency` or `stop` for a deadline
/// `hours_left` away (`stop`: under `PROOF_HOURS`, where lc-handoff.sh starts no private proof; the
/// follower itself stops `ws_margin_s` before the deadline).
pub fn alarm_level(hours_left: f64, a: &AlarmHours) -> &'static str {
    if hours_left < a.stop as f64 {
        "stop"
    } else if hours_left < a.emergency as f64 {
        "emergency"
    } else if hours_left < a.page as f64 {
        "page"
    } else if hours_left < a.warn as f64 {
        "warn"
    } else {
        "ok"
    }
}

/// R10: the deferral for one update, in seconds, `0..=max_s`: `SHA256("lc-follower/defer/v1" ‖
/// operator ‖ instance ‖ target)` mod (max_s + 1). Different for every update (the target changes)
/// and for every operator, so which operator sends first changes from update to update.
pub fn deferral_s(operator: &[u8; 32], instance: &[u8; 32], target: &str, max_s: u64) -> u64 {
    if max_s == 0 {
        return 0;
    }
    let h = sha256(&[b"lc-follower/defer/v1", operator, instance, target.as_bytes()]);
    u64::from_le_bytes(h[..8].try_into().unwrap()) % (max_s + 1)
}

/// R5: the wait after `failures` failures in a row: 30 s doubling to 15 min, never less than a
/// `Retry-After` the endpoint gave.
pub fn backoff_s(failures: u32, retry_after_s: Option<u64>) -> u64 {
    let base = 30u64.saturating_mul(1u64 << failures.saturating_sub(1).min(5)).min(900);
    base.max(retry_after_s.unwrap_or(0).min(3600))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(slot: u64, next: bool) -> Store {
        Store {
            instance_id: [1; 32],
            evm_chain_id: 11_155_111,
            slot,
            proposer_index: 0,
            beacon_root: [0; 32],
            block_hash: [2; 32],
            state_root: None,
            block_number: None,
            current_committee: [3; 32],
            next_committee: next.then_some([4; 32]),
            updates: 0,
        }
    }
    fn config() -> InstanceConfig {
        InstanceConfig {
            evm_chain_id: 11_155_111,
            genesis_validators_root: [0; 32],
            genesis_time: 1_655_733_600,
            seconds_per_slot: 12,
            forks: vec![(0, [0; 4]); 8],
            checkpoint: [0; 32],
            min_participants: 342,
            salt: [0; 32],
        }
    }
    fn policy() -> Policy {
        Policy { finality_interval_s: 1800, balance_floor: 1000, ws_margin_s: 3600, ..Policy::default() }
    }
    fn now_for(slot: u64) -> u64 {
        config().slot_ms(slot).unwrap()
    }
    const P: u64 = 1416 * SLOTS_PER_PERIOD;

    #[test]
    fn unknown_next_committee_asks_for_the_store_s_own_period_update() {
        let s = store(P + 100, false);
        let d = decide(&s, &config(), Finality { signature_slot: P + 200, finalized_slot: P + 190 }, 10_000, now_for(P + 200), &policy());
        assert_eq!(d, Decision::Do(Step::Period { period: 1416 }));
    }

    #[test]
    fn several_periods_behind_catches_up_one_period_at_a_time() {
        let s = store(P + 100, true);
        let eth = Finality { signature_slot: P + 3 * SLOTS_PER_PERIOD + 50, finalized_slot: P + 3 * SLOTS_PER_PERIOD + 10 };
        assert_eq!(decide(&s, &config(), eth, 10_000, now_for(eth.signature_slot), &policy()), Decision::Do(Step::Period { period: 1417 }));
        // after the rotation the next committee is unknown again: that period's own update
        let s2 = store(P + SLOTS_PER_PERIOD + 5, false);
        assert_eq!(decide(&s2, &config(), eth, 10_000, now_for(eth.signature_slot), &policy()), Decision::Do(Step::Period { period: 1417 }));
        // one period behind with the next committee known: a finality update signed by it
        let s3 = store(P + 2 * SLOTS_PER_PERIOD + 5, true);
        assert_eq!(decide(&s3, &config(), eth, 10_000, now_for(eth.signature_slot), &policy()), Decision::Do(Step::Finality { after_slot: s3.slot, target_slot: eth.finalized_slot }));
    }

    #[test]
    fn finality_waits_for_the_interval_unless_it_crosses_a_period() {
        let s = store(P + 100, true);
        let near = Finality { signature_slot: P + 140, finalized_slot: P + 132 };
        match decide(&s, &config(), near, 10_000, now_for(P + 140), &policy()) {
            Decision::Idle { until_ms, .. } => assert_eq!(until_ms, config().slot_ms(P + 100 + 150)),
            d => panic!("{d:?}"),
        }
        let due = Finality { signature_slot: P + 260, finalized_slot: P + 250 };
        assert_eq!(decide(&s, &config(), due, 10_000, now_for(P + 260), &policy()), Decision::Do(Step::Finality { after_slot: P + 100, target_slot: P + 250 }));
        let late = store(P + SLOTS_PER_PERIOD - 20, true);
        let cross = Finality { signature_slot: P + SLOTS_PER_PERIOD + 30, finalized_slot: P + SLOTS_PER_PERIOD + 5 };
        assert_eq!(decide(&late, &config(), cross, 10_000, now_for(cross.signature_slot), &policy()), Decision::Do(Step::Finality { after_slot: late.slot, target_slot: cross.finalized_slot }));
        let same = Finality { signature_slot: P + 110, finalized_slot: P + 100 };
        assert!(matches!(decide(&s, &config(), same, 10_000, now_for(P + 110), &policy()), Decision::Idle { until_ms: None, .. }));
    }

    #[test]
    fn stops_under_the_floor_and_at_the_weak_subjectivity_bound() {
        let s = store(P + 100, true);
        let eth = Finality { signature_slot: P + 400, finalized_slot: P + 390 };
        assert!(matches!(decide(&s, &config(), eth, 999, now_for(P + 400), &policy()), Decision::Stop { .. }));
        let bound = config().ws_deadline_ms(P + 100).unwrap();
        match decide(&s, &config(), eth, 10_000, bound - 3_600_000, &policy()) {
            Decision::Stop { why } => assert!(why.starts_with("RFP021-E04"), "{why}"),
            d => panic!("{d:?}"),
        }
        assert!(matches!(decide(&s, &config(), eth, 10_000, bound - 3_600_001, &policy()), Decision::Do(_)));
    }

    #[test]
    fn deferral_changes_per_update_and_per_operator() {
        let (a, b, i) = ([1u8; 32], [2u8; 32], [9u8; 32]);
        let targets: Vec<String> = (0..200).map(|k| format!("finality-after:{}", 1000 + 32 * k)).collect();
        let da: Vec<u64> = targets.iter().map(|t| deferral_s(&a, &i, t, 300)).collect();
        let db: Vec<u64> = targets.iter().map(|t| deferral_s(&b, &i, t, 300)).collect();
        assert!(da.iter().all(|d| *d <= 300));
        let a_first = da.iter().zip(&db).filter(|(x, y)| x < y).count();
        let b_first = da.iter().zip(&db).filter(|(x, y)| y < x).count();
        // over 200 updates each operator goes first a fair share of the time
        assert!(a_first > 70 && b_first > 70, "a first {a_first}, b first {b_first}");
        assert_eq!(deferral_s(&a, &i, "finality:1", 0), 0);
        assert_eq!(deferral_s(&a, &i, "x", 300), deferral_s(&a, &i, "x", 300), "deterministic: a restart keeps the same deferral");
    }

    #[test]
    fn backoff_doubles_from_30_s_to_15_min_and_honours_retry_after() {
        assert_eq!(backoff_s(1, None), 30);
        assert_eq!(backoff_s(2, None), 60);
        assert_eq!(backoff_s(5, None), 480);
        assert_eq!(backoff_s(6, None), 900);
        assert_eq!(backoff_s(40, None), 900);
        assert_eq!(backoff_s(1, Some(120)), 120);
        assert_eq!(backoff_s(0, None), 30);
    }

    #[test]
    fn the_period_gate_follows_lc_handoff() {
        let c = config();
        let p = policy();
        let end = period_end_ms(&c, 1416).unwrap();
        assert_eq!(end, config().slot_ms(1417 * SLOTS_PER_PERIOD).unwrap());
        let early = end - 7 * 3_600_000;
        let late = end - 5 * 3_600_000;
        // under MIN_SIGNERS: wait until the period's last 6 h, then go
        match period_gate(1416, Some(450), None, early, &c, &p) {
            Gate::Wait { why, needs_look: false } => assert!(why.contains("450/512, under 470") && why.contains("ends in 7.0 h"), "{why}"),
            g => panic!("{g:?}"),
        }
        assert_eq!(period_gate(1416, Some(450), None, late, &c, &p), Gate::Go);
        assert_eq!(period_gate(1416, Some(470), None, early, &c, &p), Gate::Go);
        assert_eq!(period_gate(1416, None, None, early, &c, &p), Gate::Go, "an unknown count does not hold the Begin back");
        // after a Finish over the cap at 458: wait for more than 458, even in the last hours
        for best in [None, Some(450), Some(458)] {
            match period_gate(1416, best, Some(458), late, &c, &p) {
                Gate::Wait { why, needs_look: false } => assert!(why.contains("not more than the 458/512"), "{why}"),
                g => panic!("{g:?}"),
            }
        }
        assert_eq!(period_gate(1416, Some(459), Some(458), late, &c, &p), Gate::Go);
        match period_gate(1416, Some(459), Some(458), early, &c, &p) {
            Gate::Wait { why, .. } => assert!(why.contains("459/512, under 470"), "a better update still waits for MIN_SIGNERS: {why}"),
            g => panic!("{g:?}"),
        }
        match period_gate(1416, Some(400), Some(458), end + 1, &c, &p) {
            Gate::Wait { why, needs_look: true } => assert!(why.contains("NEEDS A LOOK"), "{why}"),
            g => panic!("{g:?}"),
        }
    }

    #[test]
    fn alarm_tiers() {
        let a = Policy::default().alarm_hours;
        assert_eq!([100.0, 95.9, 47.0, 17.5, 5.9].map(|h| alarm_level(h, &a)), ["ok", "warn", "page", "emergency", "stop"]);
    }
}
