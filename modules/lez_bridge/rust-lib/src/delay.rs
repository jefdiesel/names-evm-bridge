// SPDX-License-Identifier: MIT OR Apache-2.0
//! Randomised client-side claim and release delay (RFP-022 U5, DESIGN.md §6.1a).
//!
//! Each deposit gets a single random claim time uniform between 1 h and 48 h after it becomes
//! claimable, drawn once from the OS cryptographic random source (`getrandom`) and persisted in
//! `positions.json`. Each exit likewise gets a single random release time within 24 h after the
//! exit root's own vault delay ends.
//!
//! The draw is purely client-side: never sent to any server, never logged, and never placed in a
//! claim, a relay request, a settlement request, a release code, or an event. Before the ready
//! time, Claim and Release refuse to send unless the person explicitly chooses `claim_early` and
//! confirms the timing leak (`confirm_weaker: true`), which is recorded per deposit/exit.

use crate::privacy;
use crate::store::Store;
use crate::util;
use serde_json::{json, Value};

/// Minimum random privacy delay for a claim: 1 hour (seconds).
pub const CLAIM_DELAY_MIN_S: u64 = 3_600;
/// Maximum random privacy delay for a claim: 48 hours (seconds). At 10 deposits of the amount a day an outsider who
/// knows this rule names the right one 5 % of the time (24 h: 10 %; claiming at once: 83 %); at one a day, 44 % (24 h:
/// 64 %). `privacy::guess` computes it; a simulation (20,000 runs a row, 2026-12-27) agrees within 0.3 points.
pub const CLAIM_DELAY_MAX_S: u64 = 48 * 3_600;
/// Minimum random privacy delay for a release after the exit root's own delay ends: 1 second.
pub const RELEASE_DELAY_MIN_S: u64 = 1;
/// Maximum random privacy delay for a release after the exit root's own delay ends: 24 hours.
pub const RELEASE_DELAY_MAX_S: u64 = 24 * 3_600;

/// Plain explanation shown on screens and in refusal messages for a deposit's random privacy delay.
pub const CLAIM_DELAY_WHY: &str = "Waiting a random time makes it harder to guess which deposit is yours among others of the same amount.";
/// Plain explanation shown on screens and in refusal messages for an exit's random privacy delay.
pub const RELEASE_DELAY_WHY: &str = "Waiting a random time makes it harder to guess which withdrawal is yours among others of the same amount.";
/// Plain message when an exit has no known vault `releasable_at` time yet (no draw happens).
pub const RELEASE_WAIT_NOT_STARTED: &str = "This exit cannot be released yet; the wait starts once the exit can be released. Nothing was sent.";

/// Current Unix time in seconds, using the Round 29 fake clock in unit tests and wall-clock time
/// in production.
pub fn now_s() -> u64 {
    crate::retry::clock::now_ms() / 1_000
}

/// Draws a uniformly distributed integer in `min_s..=max_s` using the OS cryptographic random
/// source (`getrandom`) with rejection sampling to avoid modulo bias. Never time-seeded.
pub fn draw_uniform_inclusive(min_s: u64, max_s: u64) -> Result<u64, String> {
    if min_s > max_s {
        return Err("invalid delay range".to_owned());
    }
    let span = max_s
        .checked_sub(min_s)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| "delay range overflowed".to_owned())?;
    if span == 1 {
        return Ok(min_s);
    }
    // Rejection threshold: largest multiple of `span` that fits in `u64`.
    let limit = u64::MAX - (u64::MAX % span);
    loop {
        let mut buf = [0u8; 8];
        getrandom::getrandom(&mut buf).map_err(|e| format!("no randomness from the OS: {e}"))?;
        let v = u64::from_le_bytes(buf);
        if v < limit {
            return Ok(min_s + (v % span));
        }
    }
}

/// Draws a uniform random claim delay in `1 h..=48 h` (`3_600..=172_800` s).
pub fn draw_claim_delay_s() -> Result<u64, String> {
    draw_uniform_inclusive(CLAIM_DELAY_MIN_S, CLAIM_DELAY_MAX_S)
}

/// Draws a uniform random release delay in `1 s..=24 h` (`1..=86_400` s).
pub fn draw_release_delay_s() -> Result<u64, String> {
    draw_uniform_inclusive(RELEASE_DELAY_MIN_S, RELEASE_DELAY_MAX_S)
}

/// Persisted privacy delay state for one deposit or one exit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayState {
    pub delay_s: Option<u64>,
    pub ready_at: u64,
    pub early_override: bool,
    pub early_override_at: Option<u64>,
}

impl DelayState {
    pub fn waiting(&self, now_s: u64) -> bool {
        now_s < self.ready_at
    }

    pub fn remaining_s(&self, now_s: u64) -> u64 {
        self.ready_at.saturating_sub(now_s)
    }

    /// Local UI view for a deposit's claim delay. Never includes the raw `delay_s` offset.
    pub fn to_claim_json(&self, now_s: u64) -> Value {
        json!({
            "waiting": self.waiting(now_s),
            "ready_at": self.ready_at,
            "remaining_s": self.remaining_s(now_s),
            "why": CLAIM_DELAY_WHY,
            "override_recorded": self.early_override,
        })
    }

    /// Local UI view for an exit's release delay. Never includes the raw `delay_s` offset.
    pub fn to_release_json(&self, now_s: u64) -> Value {
        json!({
            "waiting": self.waiting(now_s),
            "ready_at": self.ready_at,
            "remaining_s": self.remaining_s(now_s),
            "why": RELEASE_DELAY_WHY,
            "override_recorded": self.early_override,
        })
    }
}

/// Formats a Unix epoch timestamp (seconds) as `"DD Mon HH:MM UTC"` (matching `logic.mjs` `dateText`).
pub fn format_utc_time(epoch_s: u64) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let days = (epoch_s / 86_400) as i64;
    let sod = epoch_s % 86_400;
    let hh = sod / 3_600;
    let mi = (sod % 3_600) / 60;
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{d} {} {hh:02}:{mi:02} UTC", MONTHS[(m - 1) as usize])
}

fn read_deposit_delay_from(obj: &Value) -> Option<DelayState> {
    let ready_at = obj["claim_after"].as_u64().filter(|&t| t > 0)?;
    Some(DelayState {
        delay_s: obj["claim_delay_s"].as_u64(),
        ready_at,
        early_override: obj["claim_early"] == true,
        early_override_at: obj["claim_early_at"].as_u64(),
    })
}

fn write_deposit_delay_to(obj: &mut Value, state: &DelayState) {
    if let Some(m) = obj.as_object_mut() {
        if let Some(d) = state.delay_s {
            m.insert("claim_delay_s".into(), Value::from(d));
        }
        m.insert("claim_after".into(), Value::from(state.ready_at));
        if state.early_override {
            m.insert("claim_early".into(), Value::from(true));
        }
        if let Some(at) = state.early_override_at {
            m.insert("claim_early_at".into(), Value::from(at));
        }
    }
}

/// Reads an existing persisted claim delay for deposit `id` without drawing a new one.
pub fn get_deposit_claim_delay(store: &Store, id: &str) -> Result<Option<DelayState>, String> {
    let all = store.load()?;
    if let Some(d) = all["deposits"].as_array().and_then(|l| l.iter().find(|x| x["id"] == id)) {
        if let Some(st) = read_deposit_delay_from(d) {
            return Ok(Some(st));
        }
    }
    if let Some(entry) = all["claim_delays"].get(id) {
        if let Some(st) = read_deposit_delay_from(entry) {
            return Ok(Some(st));
        }
    }
    Ok(None)
}

/// Repairs a legacy Round 32/33 claim draw that was made before the deposit was anchored.
///
/// When a deposit is first seen anchored (no `claim_anchored_at` stored yet) and its stored
/// `claim_after` was drawn before `now_s`, re-anchors it once to `now_s + same_offset`
/// (never earlier than the stored `claim_after`) and stamps `claim_anchored_at`.
fn reanchor_if_early_draw(obj: &mut Value, st: &mut DelayState, now_s: u64) -> bool {
    if obj["claim_anchored_at"].as_u64().is_some_and(|t| t > 0) {
        return false;
    }
    if let Some(d) = st.delay_s {
        let drawn_at = st.ready_at.saturating_sub(d);
        if drawn_at < now_s {
            let reanchored = now_s.saturating_add(d).max(st.ready_at);
            st.ready_at = reanchored;
            obj["claim_after"] = Value::from(reanchored);
        }
    }
    obj["claim_anchored_at"] = Value::from(now_s.max(1));
    true
}

/// Removes a `claim_delays` entry once it lives on its deposit row (and drops the empty map).
fn prune_claim_delay_entry(all: &mut Value, id: &str) -> bool {
    let removed = all["claim_delays"]
        .as_object_mut()
        .and_then(|m| m.remove(id))
        .is_some();
    if removed && all["claim_delays"].as_object().is_some_and(|m| m.is_empty()) {
        if let Some(root) = all.as_object_mut() {
            root.remove("claim_delays");
        }
    }
    removed
}

/// Ensures deposit `id` has a single random `claim_after` persisted in `positions.json`.
///
/// - If already stored on the deposit (or in `claim_delays` for an external claim file), keeps
///   that exact value without ever re-drawing. If a legacy Round 32/33 draw was made before the
///   deposit was first seen anchored (no `claim_anchored_at`), re-anchors it once to the anchored
///   time plus the same offset (never earlier than the stored time).
/// - When a `claim_delays` entry is migrated onto its deposit row, prunes it from `claim_delays`.
/// - If not stored yet (including an existing position already claimable before this round), draws
///   a uniform delay in `1 h..=48 h` from `now_s` and persists it so it survives restarts and is
///   never in the past.
pub fn ensure_deposit_claim_after(store: &Store, id: &str, now_s: u64) -> Result<DelayState, String> {
    let mut all = store.load()?;
    let dep_idx = all["deposits"]
        .as_array()
        .and_then(|l| l.iter().position(|x| x["id"] == id));

    if let Some(idx) = dep_idx {
        if let Some(mut st) = read_deposit_delay_from(&all["deposits"][idx]) {
            let mut dirty = reanchor_if_early_draw(&mut all["deposits"][idx], &mut st, now_s);
            dirty |= prune_claim_delay_entry(&mut all, id);
            if dirty {
                store.save(&all)?;
            }
            return Ok(st);
        }
        // Migrate any delay previously drawn via an external claim file check for this same deposit,
        // and prune the migrated `claim_delays` entry.
        if let Some(mut st) = all["claim_delays"].get(id).and_then(read_deposit_delay_from) {
            let migrated_anchored_at = all["claim_delays"]
                .get(id)
                .and_then(|e| e["claim_anchored_at"].as_u64())
                .filter(|&t| t > 0);
            write_deposit_delay_to(&mut all["deposits"][idx], &st);
            if let Some(a) = migrated_anchored_at {
                all["deposits"][idx]["claim_anchored_at"] = Value::from(a);
            }
            reanchor_if_early_draw(&mut all["deposits"][idx], &mut st, now_s);
            prune_claim_delay_entry(&mut all, id);
            store.save(&all)?;
            return Ok(st);
        }
        let delay_s = draw_claim_delay_s()?;
        let st = DelayState {
            delay_s: Some(delay_s),
            ready_at: now_s.saturating_add(delay_s),
            early_override: all["deposits"][idx]["claim_early"] == true,
            early_override_at: all["deposits"][idx]["claim_early_at"].as_u64(),
        };
        write_deposit_delay_to(&mut all["deposits"][idx], &st);
        all["deposits"][idx]["claim_anchored_at"] = Value::from(now_s.max(1));
        prune_claim_delay_entry(&mut all, id);
        store.save(&all)?;
        return Ok(st);
    }

    if let Some(mut st) = all["claim_delays"].get(id).and_then(read_deposit_delay_from) {
        if let Some(entry) = all["claim_delays"].get_mut(id) {
            if reanchor_if_early_draw(entry, &mut st, now_s) {
                store.save(&all)?;
            }
        }
        return Ok(st);
    }
    let delay_s = draw_claim_delay_s()?;
    let st = DelayState {
        delay_s: Some(delay_s),
        ready_at: now_s.saturating_add(delay_s),
        early_override: false,
        early_override_at: None,
    };
    if !all["claim_delays"].is_object() {
        all["claim_delays"] = json!({});
    }
    let mut entry = json!({});
    write_deposit_delay_to(&mut entry, &st);
    entry["claim_anchored_at"] = Value::from(now_s.max(1));
    all["claim_delays"][id] = entry;
    store.save(&all)?;
    Ok(st)
}

/// Takes a recorded early choice back (the claim it was made for was refused, nothing was sent). The drawn time stays.
pub fn forget_deposit_claim_early(store: &Store, id: &str) -> Result<(), String> {
    let mut all = store.load()?;
    let strip = |o: &mut Value| {
        if let Some(m) = o.as_object_mut() {
            m.remove("claim_early");
            m.remove("claim_early_at");
        }
    };
    if let Some(d) = all["deposits"].as_array_mut().and_then(|l| l.iter_mut().find(|x| x["id"] == id)) {
        strip(d);
    }
    if let Some(e) = all["claim_delays"].as_object_mut().and_then(|m| m.get_mut(id)) {
        strip(e);
    }
    store.save(&all)
}

/// Records the per-deposit `claim_early` override in `positions.json`.
pub fn record_deposit_claim_early(store: &Store, id: &str, now_s: u64) -> Result<(), String> {
    let mut all = store.load()?;
    let mut updated = false;
    if let Some(list) = all["deposits"].as_array_mut() {
        if let Some(d) = list.iter_mut().find(|x| x["id"] == id) {
            d["claim_early"] = Value::from(true);
            d["claim_early_at"] = Value::from(now_s);
            updated = true;
        }
    }
    if let Some(map) = all["claim_delays"].as_object_mut() {
        if let Some(entry) = map.get_mut(id) {
            entry["claim_early"] = Value::from(true);
            entry["claim_early_at"] = Value::from(now_s);
            updated = true;
        }
    }
    if !updated {
        if !all["claim_delays"].is_object() {
            all["claim_delays"] = json!({});
        }
        all["claim_delays"][id] = json!({ "claim_early": true, "claim_early_at": now_s });
    }
    store.save(&all)
}

/// Ensures an exit record (`send_backs` entry or `redeems` piece) has a single random
/// `release_after` drawn once within 24 h after the exit root's own delay (`releasable_at`) ends.
///
/// Refuses without drawing when `releasable_at == 0` (unknown / no exit root yet). For an existing
/// exit whose `releasable_at` already passed before first read, anchors from `now_s` so the first
/// read never yields a time in the past. When a known `releasable_at` is later than `release_base`,
/// re-anchors to `releasable_at + the same drawn offset`. If the vault's admin lowers
/// `releasable_at` before the delay ends, shifts `release_after` forward with the same drawn
/// offset (never re-drawn, never before `releasable_at + offset`, never anchoring before `now_s`).
///
/// Returns `(state, changed)` so callers persist only when the record changed.
pub fn ensure_exit_release_after(rec: &mut Value, releasable_at: u64, now_s: u64) -> Result<(DelayState, bool), String> {
    if releasable_at == 0 {
        return Err(RELEASE_WAIT_NOT_STARTED.to_owned());
    }
    if let Some(existing_after) = rec["release_after"].as_u64().filter(|&t| t > 0) {
        let delay_s = rec["release_delay_s"].as_u64();
        let old_base = rec["release_base"].as_u64();
        let mut ready_at = existing_after;
        let mut changed = false;
        if let Some(d) = delay_s {
            let ob = old_base.unwrap_or_else(|| existing_after.saturating_sub(d));
            if releasable_at > ob {
                // Known releasable_at is later than the previous base: re-anchor with the same drawn offset.
                let new_base = releasable_at;
                ready_at = new_base.saturating_add(d);
                rec["release_base"] = Value::from(new_base);
                rec["release_after"] = Value::from(ready_at);
                changed = true;
            } else if releasable_at < ob {
                // If the vault's delay was lowered on chain (or a fast local clock was corrected),
                // shift forward with the same drawn offset, never before releasable_at + d and
                // never anchoring before now_s.
                let new_base = releasable_at.max(now_s);
                if new_base < ob {
                    ready_at = new_base.saturating_add(d);
                    rec["release_base"] = Value::from(new_base);
                    rec["release_after"] = Value::from(ready_at);
                    changed = true;
                }
            }
            // Clock invariant: regardless of local clock skew or later clock correction,
            // ready_at may never fall before the chain's releasable_at + drawn offset.
            let min_ready = releasable_at.saturating_add(d);
            if ready_at < min_ready {
                ready_at = min_ready;
                rec["release_base"] = Value::from(releasable_at);
                rec["release_after"] = Value::from(ready_at);
                changed = true;
            }
        }
        return Ok((
            DelayState {
                delay_s,
                ready_at,
                early_override: rec["claim_early"] == true,
                early_override_at: rec["claim_early_at"].as_u64(),
            },
            changed,
        ));
    }
    let delay_s = draw_release_delay_s()?;
    let base = releasable_at.max(now_s);
    let ready_at = base.saturating_add(delay_s);
    rec["release_delay_s"] = Value::from(delay_s);
    rec["release_base"] = Value::from(base);
    rec["release_after"] = Value::from(ready_at);
    Ok((
        DelayState {
            delay_s: Some(delay_s),
            ready_at,
            early_override: rec["claim_early"] == true,
            early_override_at: rec["claim_early_at"].as_u64(),
        },
        true,
    ))
}

/// Gives the exit record `to` the wait `from` has (an exit can have two: its plan's piece and the send-back that
/// follows it). Says whether that changed anything. A skipped wait stays skipped in both.
pub fn copy_wait(from: &Value, to: &mut Value) -> bool {
    let mut changed = false;
    for f in ["releasable_at", "release_after", "release_delay_s", "release_base", "claim_early", "claim_early_at"] {
        if !from[f].is_null() && from[f] != to[f] {
            to[f] = from[f].clone();
            changed = true;
        }
    }
    changed
}

/// Reads an existing release delay on an exit record without drawing.
pub fn read_exit_release_delay(rec: &Value) -> Option<DelayState> {
    let ready_at = rec["release_after"].as_u64().filter(|&t| t > 0)?;
    Some(DelayState {
        delay_s: rec["release_delay_s"].as_u64(),
        ready_at,
        early_override: rec["claim_early"] == true,
        early_override_at: rec["claim_early_at"].as_u64(),
    })
}

/// Records the per-exit `claim_early` override on an exit record.
pub fn record_exit_release_early(rec: &mut Value, now_s: u64) {
    rec["claim_early"] = Value::from(true);
    rec["claim_early_at"] = Value::from(now_s);
}

/// Enforces a deposit's random claim delay before sending/proposing a new claim.
///
/// Returns `Ok(true)` if the user explicitly chose and confirmed `claim_early` while waiting,
/// `Ok(false)` if the random delay has already passed, or `Err(plain message)` when blocked.
pub fn check_claim_gate(state: &DelayState, options: &Value, now_s: u64) -> Result<bool, String> {
    if !state.waiting(now_s) {
        return Ok(false);
    }
    if options["claim_early"] != true {
        return Err(format!(
            "This deposit is waiting its random privacy delay until {} (in {}). {CLAIM_DELAY_WHY} To claim earlier, choose claim_early and confirm what it leaks (claim_early: true, confirm_weaker: true). Nothing was sent.",
            format_utc_time(state.ready_at),
            util::duration_text(state.remaining_s(now_s)),
        ));
    }
    privacy::require_confirmation(&json!({
        "flow": "claim",
        "claim_early": true,
        "confirm_weaker": options["confirm_weaker"] == true,
    }))?;
    Ok(true)
}

/// Enforces a deposit's random claim delay for paths that take no options JSON (such as
/// `relayed_claim_build` / `relayed_claim_submit`), allowing the action once the delay has passed
/// or once `claim_early` was confirmed and recorded for this deposit.
pub fn check_claim_ready_or_recorded(state: &DelayState, now_s: u64) -> Result<(), String> {
    if !state.waiting(now_s) || state.early_override {
        return Ok(());
    }
    Err(format!(
        "This deposit is waiting its random privacy delay until {} (in {}). {CLAIM_DELAY_WHY} To claim earlier, confirm claim_early first (claim_early: true, confirm_weaker: true). Nothing was sent.",
        format_utc_time(state.ready_at),
        util::duration_text(state.remaining_s(now_s)),
    ))
}

/// Enforces an exit's random release delay before releasing or handing off to settlement.
///
/// Returns `Ok(true)` if the user explicitly chose and confirmed `claim_early` while waiting,
/// `Ok(false)` if the random delay has already passed, or `Err(plain message)` when blocked.
pub fn check_release_gate(state: &DelayState, options: &Value, now_s: u64) -> Result<bool, String> {
    if !state.waiting(now_s) {
        return Ok(false);
    }
    if options["claim_early"] != true {
        return Err(format!(
            "This exit is waiting its random privacy delay until {} (in {}). {RELEASE_DELAY_WHY} To release earlier, choose claim_early and confirm what it leaks (claim_early: true, confirm_weaker: true). Nothing was sent.",
            format_utc_time(state.ready_at),
            util::duration_text(state.remaining_s(now_s)),
        ));
    }
    privacy::require_confirmation(&json!({
        "flow": "redeem",
        "claim_early": true,
        "confirm_weaker": options["confirm_weaker"] == true,
    }))?;
    Ok(true)
}

/// Enforces an exit's random release delay for single-argument release paths (such as
/// `send_back_release_code`), allowing release once the delay has passed or once `claim_early`
/// was confirmed and recorded for this exit.
pub fn check_release_ready_or_recorded(state: &DelayState, now_s: u64) -> Result<(), String> {
    if !state.waiting(now_s) || state.early_override {
        return Ok(());
    }
    Err(format!(
        "This exit is waiting its random privacy delay until {} (in {}). {RELEASE_DELAY_WHY} To release earlier, confirm claim_early first (claim_early: true, confirm_weaker: true). Nothing was sent.",
        format_utc_time(state.ready_at),
        util::duration_text(state.remaining_s(now_s)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::clock::FakeClock;
    use crate::store;

    fn temp_store(tag: &str) -> (Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lez-bridge-delay-{tag}-{}-{}",
            std::process::id(),
            util::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        (Store::at(&dir), dir)
    }

    #[test]
    fn claim_and_release_draws_stay_within_bounds_and_pass_uniformity_smoke_test() {
        const N: usize = 10_000;
        const BUCKETS: usize = 10;

        // Claim delay: uniform in [3_600, 172_800] (1 h to 48 h).
        let mut claim_counts = [0usize; BUCKETS];
        let claim_span = (CLAIM_DELAY_MAX_S - CLAIM_DELAY_MIN_S + 1) as f64;
        let mut claim_sum = 0f64;
        for _ in 0..N {
            let d = draw_claim_delay_s().unwrap();
            assert!(
                (CLAIM_DELAY_MIN_S..=CLAIM_DELAY_MAX_S).contains(&d),
                "claim delay {d} out of [1h, 24h]"
            );
            let b = (((d - CLAIM_DELAY_MIN_S) as f64 / claim_span) * BUCKETS as f64) as usize;
            claim_counts[b.min(BUCKETS - 1)] += 1;
            claim_sum += d as f64;
        }
        // Chi-squared with df = 9: critical value at p = 1e-6 is ~40.0.
        let expected = N as f64 / BUCKETS as f64;
        let chi2_claim: f64 = claim_counts
            .iter()
            .map(|&c| {
                let diff = c as f64 - expected;
                diff * diff / expected
            })
            .sum();
        assert!(chi2_claim < 40.0, "claim delay failed uniformity chi2={chi2_claim:.2} counts={claim_counts:?}");
        let claim_mean = claim_sum / N as f64;
        let target_claim_mean = (CLAIM_DELAY_MIN_S + CLAIM_DELAY_MAX_S) as f64 / 2.0; // 45_000
        assert!(
            (claim_mean - target_claim_mean).abs() < 2_000.0,
            "claim mean {claim_mean:.1} far from {target_claim_mean:.1}"
        );

        // Release delay: uniform in [1, 86_400] (within 24 h).
        let mut rel_counts = [0usize; BUCKETS];
        let rel_span = (RELEASE_DELAY_MAX_S - RELEASE_DELAY_MIN_S + 1) as f64;
        let mut rel_sum = 0f64;
        for _ in 0..N {
            let d = draw_release_delay_s().unwrap();
            assert!(
                (RELEASE_DELAY_MIN_S..=RELEASE_DELAY_MAX_S).contains(&d),
                "release delay {d} out of [1s, 24h]"
            );
            let b = (((d - RELEASE_DELAY_MIN_S) as f64 / rel_span) * BUCKETS as f64) as usize;
            rel_counts[b.min(BUCKETS - 1)] += 1;
            rel_sum += d as f64;
        }
        let chi2_rel: f64 = rel_counts
            .iter()
            .map(|&c| {
                let diff = c as f64 - expected;
                diff * diff / expected
            })
            .sum();
        assert!(chi2_rel < 40.0, "release delay failed uniformity chi2={chi2_rel:.2} counts={rel_counts:?}");
        let rel_mean = rel_sum / N as f64;
        let target_rel_mean = (RELEASE_DELAY_MIN_S + RELEASE_DELAY_MAX_S) as f64 / 2.0; // 43_200.5
        assert!(
            (rel_mean - target_rel_mean).abs() < 2_000.0,
            "release mean {rel_mean:.1} far from {target_rel_mean:.1}"
        );
    }

    #[test]
    fn draw_persists_across_reloads_and_is_never_redrawn() {
        let clock = FakeClock::new(1_750_000_000_000);
        let (store, dir) = temp_store("persist");
        let dep = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x1111111111111111111111111111111111111111111111111111111111111111",
            "0x22",
            "module",
        );
        let id = dep["id"].as_str().unwrap().to_owned();
        store.put_deposit(dep).unwrap();

        let first = ensure_deposit_claim_after(&store, &id, now_s()).unwrap();
        assert!(first.ready_at >= now_s() + CLAIM_DELAY_MIN_S);
        assert!(first.ready_at <= now_s() + CLAIM_DELAY_MAX_S);
        assert!(!first.early_override);

        // Advance time and reload a fresh Store handle: exact same draw, never re-drawn.
        clock.advance_s(1_200);
        let reloaded = Store::at(&dir);
        let second = ensure_deposit_claim_after(&reloaded, &id, now_s()).unwrap();
        assert_eq!(second.ready_at, first.ready_at);
        assert_eq!(second.delay_s, first.delay_s);

        // Even after the delay expires, it is still never re-drawn.
        clock.advance_s(CLAIM_DELAY_MAX_S + 60);
        let third = ensure_deposit_claim_after(&reloaded, &id, now_s()).unwrap();
        assert_eq!(third.ready_at, first.ready_at);
        assert!(!third.waiting(now_s()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_gate_refuses_before_ready_allows_after_and_records_confirmed_override() {
        let clock = FakeClock::new(1_750_000_000_000);
        let (store, dir) = temp_store("gate");
        let dep = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x3333333333333333333333333333333333333333333333333333333333333333",
            "0x44",
            "module",
        );
        let id = dep["id"].as_str().unwrap().to_owned();
        store.put_deposit(dep).unwrap();

        let st = ensure_deposit_claim_after(&store, &id, now_s()).unwrap();

        // 1. Before ready_at without claim_early -> refused with plain reason.
        let err_no_early = check_claim_gate(&st, &json!({}), now_s()).unwrap_err();
        assert!(err_no_early.contains(CLAIM_DELAY_WHY), "{err_no_early}");
        assert!(err_no_early.contains("Nothing was sent"), "{err_no_early}");

        // 2. With claim_early but without confirm_weaker -> refused naming confirmation & leak.
        let err_no_confirm = check_claim_gate(&st, &json!({ "claim_early": true }), now_s()).unwrap_err();
        assert!(err_no_confirm.contains("confirm_weaker"), "{err_no_confirm}");
        assert!(err_no_confirm.to_ascii_lowercase().contains("timing"), "{err_no_confirm}");

        // 3. With claim_early + confirm_weaker -> allowed and recorded per deposit.
        let used = check_claim_gate(&st, &json!({ "claim_early": true, "confirm_weaker": true }), now_s()).unwrap();
        assert!(used);
        assert!(check_claim_ready_or_recorded(&st, now_s()).is_err());
        let view_before = st.to_claim_json(now_s());
        assert_eq!(view_before["waiting"], true);
        assert_eq!(view_before["ready_at"], st.ready_at);
        assert!(view_before.get("delay_s").is_none());
        record_deposit_claim_early(&store, &id, now_s()).unwrap();
        let reloaded = get_deposit_claim_delay(&Store::at(&dir), &id).unwrap().unwrap();
        assert!(reloaded.early_override);
        assert_eq!(reloaded.early_override_at, Some(now_s()));
        assert!(check_claim_ready_or_recorded(&reloaded, now_s()).is_ok());

        // 4. Another deposit in the same store is NOT affected by the first deposit's override.
        let dep2 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x5555555555555555555555555555555555555555555555555555555555555555",
            "0x66",
            "module",
        );
        let id2 = dep2["id"].as_str().unwrap().to_owned();
        store.put_deposit(dep2).unwrap();
        let st2 = ensure_deposit_claim_after(&store, &id2, now_s()).unwrap();
        assert!(!st2.early_override);
        assert!(check_claim_gate(&st2, &json!({}), now_s()).is_err());

        // 5. After ready_at -> allowed without override.
        let wait_s = st2.remaining_s(now_s());
        clock.advance_s(wait_s);
        let used_after = check_claim_gate(&st2, &json!({}), now_s()).unwrap();
        assert!(!used_after);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_release_past_vault_delay_gets_future_draw_and_never_redraws() {
        let clock = FakeClock::new(1_750_000_000_000);
        let mut exit = json!({ "id": "sb-legacy", "releasable_at": 1_000 });
        let (st1, changed1) = ensure_exit_release_after(&mut exit, 1_000, now_s()).unwrap();
        assert!(changed1);
        assert!(st1.ready_at >= now_s() + RELEASE_DELAY_MIN_S);
        assert!(st1.ready_at <= now_s() + RELEASE_DELAY_MAX_S);
        assert!(st1.waiting(now_s()));

        // Reload / subsequent read keeps exact same draw.
        clock.advance_s(st1.remaining_s(now_s()).saturating_sub(1).min(60));
        let (st2, changed2) = ensure_exit_release_after(&mut exit, 1_000, now_s()).unwrap();
        assert!(!changed2);
        assert_eq!(st2.ready_at, st1.ready_at);

        // Gate refuses before time, allows early only with confirmed override.
        assert!(check_release_gate(&st2, &json!({}), now_s()).is_err());
        assert!(check_release_gate(&st2, &json!({ "claim_early": true }), now_s()).is_err());
        assert!(check_release_ready_or_recorded(&st2, now_s()).is_err());
        let rview = st2.to_release_json(now_s());
        assert_eq!(rview["waiting"], true);
        assert_eq!(rview["ready_at"], st2.ready_at);
        assert!(rview.get("delay_s").is_none());
        assert_eq!(
            check_release_gate(&st2, &json!({ "claim_early": true, "confirm_weaker": true }), now_s()).unwrap(),
            true
        );
        record_exit_release_early(&mut exit, now_s());
        let recorded = read_exit_release_delay(&exit).unwrap();
        assert!(recorded.early_override);
        assert!(check_release_ready_or_recorded(&recorded, now_s()).is_ok());

        // After ready_at -> allowed without override.
        clock.advance_s(st2.remaining_s(now_s()));
        assert_eq!(check_release_gate(&st2, &json!({}), now_s()).unwrap(), false);
    }

    #[test]
    fn utc_time_formatting_matches_known_epoch() {
        // 1794571092 -> 13 Nov 2026 11:58:12 UTC (matches logic.test.mjs epoch check)
        assert_eq!(format_utc_time(0), "1 Jan 00:00 UTC");
        assert_eq!(format_utc_time(1_700_000_000), "14 Nov 22:13 UTC");
    }

    #[test]
    fn r34_item1_exit_refuses_unknown_releasable_at_and_reanchors_both_ways() {
        let base_t = 1_800_000_000u64;
        // 1. releasable_at == 0 (unknown / no root yet): refuses plainly and never draws.
        let mut exit = json!({ "id": "sb-no-root" });
        let e = ensure_exit_release_after(&mut exit, 0, base_t).unwrap_err();
        assert!(
            e.contains("the wait starts once the exit can be released"),
            "expected plain not-ready message, got: {e}"
        );
        assert!(exit.get("release_after").is_none());
        assert!(exit.get("release_delay_s").is_none());
        assert!(exit.get("release_base").is_none());

        // 2. First known releasable_at = T + 6h at now = T + 5h: anchors on T + 6h.
        let rel1 = base_t + 6 * 3_600;
        let (st1, ch1) = ensure_exit_release_after(&mut exit, rel1, base_t + 5 * 3_600).unwrap();
        assert!(ch1);
        let drawn = st1.delay_s.expect("drawn offset");
        assert_eq!(st1.ready_at, rel1 + drawn);
        assert_eq!(exit["release_base"], rel1);

        // 3. Re-anchor LATER when releasable_at > release_base (e.g. legacy early base or extended vault delay).
        let rel_later = base_t + 10 * 3_600;
        let (st_later, ch_later) = ensure_exit_release_after(&mut exit, rel_later, base_t + 5 * 3_600).unwrap();
        assert!(ch_later);
        assert_eq!(st_later.delay_s, Some(drawn), "must keep exact same drawn offset");
        assert_eq!(st_later.ready_at, rel_later + drawn);
        assert_eq!(exit["release_base"], rel_later);

        // 4. Lowered-delay shift (admin lowers releasable_at to T + 7h while now = T + 5h): shifts forward, same offset.
        let rel_lower = base_t + 7 * 3_600;
        let (st_lower, ch_lower) = ensure_exit_release_after(&mut exit, rel_lower, base_t + 5 * 3_600).unwrap();
        assert!(ch_lower);
        assert_eq!(st_lower.delay_s, Some(drawn), "must keep exact same drawn offset");
        assert_eq!(st_lower.ready_at, rel_lower + drawn);
        assert_eq!(exit["release_base"], rel_lower);

        // 5. Lowered-delay shift when releasable_at drops below now: anchors at now (never before now), same offset.
        let now_after = base_t + 6 * 3_600;
        let rel_past = base_t + 4 * 3_600;
        let (st_clamped, ch_clamped) = ensure_exit_release_after(&mut exit, rel_past, now_after).unwrap();
        assert!(ch_clamped);
        assert_eq!(st_clamped.delay_s, Some(drawn));
        assert_eq!(st_clamped.ready_at, now_after + drawn);
        assert_eq!(exit["release_base"], now_after);
    }

    #[test]
    fn r34_item7_clock_behind_chain_and_correction_never_puts_ready_before_releasable_plus_offset() {
        let chain_now = 1_800_000_000u64;
        let rel_at = chain_now + 3_600;

        // 1. Local clock is 3 h behind the chain: must anchor on chain's releasable_at, not local clock.
        let local_behind = chain_now - 3 * 3_600;
        let mut exit = json!({ "id": "sb-clock-behind" });
        let (st1, ch1) = ensure_exit_release_after(&mut exit, rel_at, local_behind).unwrap();
        assert!(ch1);
        let d = st1.delay_s.unwrap();
        assert_eq!(exit["release_base"], rel_at);
        assert_eq!(st1.ready_at, rel_at + d);

        // Local clock jumps forward to real chain time: ready_at stays releasable_at + d.
        let (st2, ch2) = ensure_exit_release_after(&mut exit, rel_at, chain_now).unwrap();
        assert!(!ch2);
        assert_eq!(st2.ready_at, rel_at + d);

        // 2. Local clock was ahead of releasable_at, then corrected backward below releasable_at:
        //    ready_at shifts only to releasable_at + d, never before releasable_at + d.
        let mut exit_fast = json!({ "id": "sb-clock-fast" });
        let (st_fast, _) = ensure_exit_release_after(&mut exit_fast, rel_at, rel_at + 5_000).unwrap();
        let d_fast = st_fast.delay_s.unwrap();
        assert_eq!(st_fast.ready_at, rel_at + 5_000 + d_fast);
        let (st_corr, ch_corr) = ensure_exit_release_after(&mut exit_fast, rel_at, local_behind).unwrap();
        assert!(ch_corr);
        assert_eq!(st_corr.ready_at, rel_at + d_fast, "clock correction must never put ready_at before releasable_at + offset");
        assert_eq!(exit_fast["release_base"], rel_at);

        // 3. Legacy/skewed record with release_after < releasable_at + d is repaired up to releasable_at + d.
        let mut skewed = json!({
            "id": "sb-skewed",
            "release_delay_s": 7_200u64,
            "release_base": rel_at,
            "release_after": rel_at + 1_000u64,
        });
        let (st_fix, ch_fix) = ensure_exit_release_after(&mut skewed, rel_at, chain_now).unwrap();
        assert!(ch_fix);
        assert_eq!(st_fix.ready_at, rel_at + 7_200);
    }

    #[test]
    fn r34_item9_claim_delays_to_deposit_migration() {
        let start_s = 1_800_900_000u64;
        let clock = FakeClock::new(start_s * 1_000);
        let (store, dir) = temp_store("migrate");

        let dep1 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x7777777777777777777777777777777777777777777777777777777777777777",
            "0x88",
            "imported",
        );
        let id1 = dep1["id"].as_str().unwrap().to_owned();
        let dep2 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x9999999999999999999999999999999999999999999999999999999999999999",
            "0xaa",
            "imported",
        );
        let id2 = dep2["id"].as_str().unwrap().to_owned();

        // 1. Before deposits exist in positions.json["deposits"], external claim file checks
        //    persist draws (and any override) in positions.json["claim_delays"].
        let ext1 = ensure_deposit_claim_after(&store, &id1, now_s()).unwrap();
        let ext2 = ensure_deposit_claim_after(&store, &id2, now_s()).unwrap();
        record_deposit_claim_early(&store, &id2, now_s() + 5).unwrap();
        let raw_before = store.load().unwrap();
        assert_eq!(raw_before["deposits"].as_array().unwrap().len(), 0);
        assert_eq!(raw_before["claim_delays"][&id1]["claim_after"], ext1.ready_at);
        assert_eq!(raw_before["claim_delays"][&id2]["claim_early"], true);

        // 2. Later the deposits are stored in positions.json["deposits"] (without delay fields),
        //    and time advances by 10 min.
        store.put_deposit(dep1).unwrap();
        store.put_deposit(dep2).unwrap();
        clock.advance_s(600);

        // 3. ensure_deposit_claim_after migrates exact claim_after, claim_delay_s, and claim_early
        //    from claim_delays onto the deposit rows without re-drawing!
        let mig1 = ensure_deposit_claim_after(&store, &id1, now_s()).unwrap();
        let mig2 = ensure_deposit_claim_after(&store, &id2, now_s()).unwrap();
        assert_eq!(mig1.ready_at, ext1.ready_at);
        assert_eq!(mig1.delay_s, ext1.delay_s);
        assert!(!mig1.early_override);
        assert_eq!(mig2.ready_at, ext2.ready_at);
        assert_eq!(mig2.delay_s, ext2.delay_s);
        assert!(mig2.early_override);
        assert_eq!(mig2.early_override_at, Some(start_s + 5));

        // 4. Reload fresh Store: migrated fields live directly on positions.json["deposits"]!
        let reloaded = Store::at(&dir);
        let d1_row = reloaded.deposit(&id1).unwrap();
        let d2_row = reloaded.deposit(&id2).unwrap();
        assert_eq!(d1_row["claim_after"], ext1.ready_at);
        assert_eq!(d1_row["claim_delay_s"], ext1.delay_s.unwrap());
        assert_eq!(d2_row["claim_after"], ext2.ready_at);
        assert_eq!(d2_row["claim_delay_s"], ext2.delay_s.unwrap());
        assert_eq!(d2_row["claim_early"], true);
        assert_eq!(d2_row["claim_early_at"], start_s + 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r36_item6_reanchors_old_early_draw_once_without_moving_earlier() {
        let t0 = 1_801_100_000u64;
        let clock = FakeClock::new(t0 * 1_000);
        let (store, dir) = temp_store("r36-item6-early-draw");

        // 1. Legacy Round 32/33 deposit drawn too early at T0 (no claim_anchored_at):
        //    offset = 7_200 s (2 h), so stored claim_after = T0 + 7_200.
        let mut dep1 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x1111111111111111111111111111111111111111111111111111111111111111",
            "0x22",
            "imported",
        );
        let id1 = dep1["id"].as_str().unwrap().to_owned();
        dep1["claim_delay_s"] = json!(7_200);
        dep1["claim_after"] = json!(t0 + 7_200);
        store.put_deposit(dep1).unwrap();

        // 2. Deposit whose stored claim_after is already later than now + offset (must never move earlier).
        let mut dep2 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x2222222222222222222222222222222222222222222222222222222222222222",
            "0x33",
            "imported",
        );
        let id2 = dep2["id"].as_str().unwrap().to_owned();
        dep2["claim_delay_s"] = json!(3_600);
        dep2["claim_after"] = json!(t0 + 20_000);
        store.put_deposit(dep2).unwrap();

        // Five hours later (T1 = T0 + 18_000), deposit 1 is first seen anchored (old claim_after would have expired!).
        clock.advance_s(18_000);
        let t1 = now_s();
        assert_eq!(t1, t0 + 18_000);
        let st1 = ensure_deposit_claim_after(&store, &id1, t1).unwrap();
        assert_eq!(st1.delay_s, Some(7_200), "must keep exact same drawn offset");
        assert_eq!(st1.ready_at, t1 + 7_200, "must re-anchor once to anchored time + same offset");

        let stored1 = store.deposit(&id1).unwrap();
        assert_eq!(stored1["claim_after"], t1 + 7_200);
        assert_eq!(stored1["claim_anchored_at"], t1);
        assert!(store::public_view(&stored1).get("claim_anchored_at").is_none(), "claim_anchored_at is internal");

        // Rewriting deposit without delay fields preserves claim_anchored_at too.
        let mut rewritten = store::public_view(&stored1);
        rewritten.as_object_mut().unwrap().remove("claim_after");
        store.put_deposit(rewritten).unwrap();
        assert_eq!(store.deposit(&id1).unwrap()["claim_anchored_at"], t1);

        // Two hours later (T2 = T1 + 7_200): must NOT re-anchor a second time!
        clock.advance_s(7_200);
        let t2 = now_s();
        let st1_again = ensure_deposit_claim_after(&store, &id1, t2).unwrap();
        assert_eq!(st1_again.ready_at, t1 + 7_200, "must only re-anchor once");

        // Deposit 2 checked at T0 + 1_000 (where T0 + 1_000 + 3_600 < stored T0 + 20_000): never moves earlier!
        let st2 = ensure_deposit_claim_after(&store, &id2, t0 + 1_000).unwrap();
        assert_eq!(st2.ready_at, t0 + 20_000, "re-anchoring must never move claim_after earlier than stored");
        assert_eq!(store.deposit(&id2).unwrap()["claim_anchored_at"], t0 + 1_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r36_item7_prunes_migrated_claim_delays_entry() {
        let start_s = 1_801_200_000u64;
        let _clock = FakeClock::new(start_s * 1_000);
        let (store, dir) = temp_store("r36-item7-prune");

        let dep1 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x3333333333333333333333333333333333333333333333333333333333333333",
            "0x44",
            "imported",
        );
        let id1 = dep1["id"].as_str().unwrap().to_owned();
        let dep2 = store::new_deposit(
            "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "dUSDC",
            0,
            100_000_000,
            "V",
            "private",
            "0x4444444444444444444444444444444444444444444444444444444444444444",
            "0x55",
            "imported",
        );
        let id2 = dep2["id"].as_str().unwrap().to_owned();

        let ext1 = ensure_deposit_claim_after(&store, &id1, now_s()).unwrap();
        let ext2 = ensure_deposit_claim_after(&store, &id2, now_s()).unwrap();
        assert!(store.load().unwrap()["claim_delays"].get(&id1).is_some());
        assert!(store.load().unwrap()["claim_delays"].get(&id2).is_some());

        // Migrate id1: id1 moves onto its deposit row AND is pruned from claim_delays, while id2 remains.
        store.put_deposit(dep1).unwrap();
        let mig1 = ensure_deposit_claim_after(&store, &id1, now_s()).unwrap();
        assert_eq!(mig1.ready_at, ext1.ready_at);
        let mid = store.load().unwrap();
        assert!(mid["claim_delays"].get(&id1).is_none(), "migrated entry must be pruned from claim_delays: {mid}");
        assert!(mid["claim_delays"].get(&id2).is_some(), "unmigrated entry must remain in claim_delays: {mid}");

        // Migrate id2: id2 is pruned too, leaving no stale claim_delays entries (and no empty map).
        store.put_deposit(dep2).unwrap();
        let mig2 = ensure_deposit_claim_after(&store, &id2, now_s()).unwrap();
        assert_eq!(mig2.ready_at, ext2.ready_at);
        let end = store.load().unwrap();
        assert!(end.get("claim_delays").is_none(), "empty claim_delays should be pruned: {end}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
