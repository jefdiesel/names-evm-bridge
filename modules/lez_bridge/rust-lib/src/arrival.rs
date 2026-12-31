// SPDX-License-Identifier: MIT OR Apache-2.0
//! When money on its way arrives: an estimate from what the chains say now, never a promise.
//!
//! `at` is null whenever a needed read failed, the bridge is paused or stopped, no bridge update holds the burn yet, or
//! the one that does is past its check and nobody finished it (`late`): neither has a fixed time, so nobody can know. `sure` says that every
//! random wait in it is drawn: until then `at` is the latest time ("by about …"), so it can only get earlier
//! unless the chain is late, and then `slipped` says so against the first estimate (`first_at`, kept on disk).

use serde_json::{json, Value};

/// Ethereum's finality, rounded up.
pub const ETH_FINAL_S: u64 = 20 * 60;
/// The light client on LEZ is moved on about every four hours.
pub const LIGHT_CLIENT_EVERY_S: u64 = 4 * 3_600;
/// From "Pay me out" to the money: the proof here, its short form, two transactions.
pub const PAYOUT_S: u64 = 15 * 60;
/// Later than the first estimate by more than this is said.
pub const SLIP_S: u64 = 30 * 60;

/// What this file keeps on a stored piece or deposit.
pub const KEPT: [&str; 7] = ["arrival_first", "arrival_since", "arrival_last", "arrival_shown", "arrival_was", "arrival_in_update", "arrival_cancelled"];

fn done(mut v: Value, keep: &mut Value, now: u64) -> Value {
    let at = v["at"].as_u64();
    if keep["arrival_first"].is_null() {
        if let Some(t) = at {
            keep["arrival_first"] = json!(t);
        }
    }
    // A jump, and what was said before it: a time never changes without a word.
    if let Some(t) = at {
        match keep["arrival_last"].as_u64() {
            Some(l) if l.abs_diff(t) <= SLIP_S => {}
            l => {
                if l.is_some() {
                    keep["arrival_was"] = keep["arrival_shown"].clone();
                }
                keep["arrival_last"] = json!(t);
            }
        }
        // Exactly what the screen says now, and when: it rounds by both, and must be quoted as it was read.
        if keep["arrival_shown"][0] != t || keep["arrival_shown"][1] != v["sure"] {
            keep["arrival_shown"] = json!([t, v["sure"], now]);
        }
    }
    v["was"] = keep["arrival_was"][0].clone();
    v["was_sure"] = keep["arrival_was"][1].clone();
    v["was_seen"] = keep["arrival_was"][2].clone();
    let first = keep["arrival_first"].as_u64();
    v["first_at"] = json!(first);
    v["slipped"] = json!(matches!((at, first), (Some(a), Some(f)) if a > f + SLIP_S));
    v["since"] = keep["arrival_since"].clone();
    v["as_of"] = json!(now);
    v
}

/// A burn in a LEZ block, on its way to Ethereum. `status`: `committee_exit_status`; `older_pending_until`: the
/// window end of an update without this burn, which holds the only slot; `vault_until`: when the vault's own delay
/// for this burn ends, which nobody can skip; `ready_at`: the end of the drawn random wait. Keeps `arrival_*` on `keep` (the stored piece).
pub fn exit(keep: &mut Value, status: Option<&Value>, older_pending_until: Option<u64>, vault_delay_s: u64, random_max_s: u64, vault_until: Option<u64>, ready_at: Option<u64>, now: u64) -> Value {
    if keep["arrival_since"].is_null() {
        keep["arrival_since"] = json!(now);
    }
    let window = status.and_then(|s| s["contest_window_s"].as_u64());
    let mut v = json!({ "at": null, "sure": false, "window_s": window, "window_end": null, "window_is_most": false, "cancelled": keep["arrival_cancelled"] == true, "ready_at": ready_at, "vault_delay_s": vault_delay_s, "vault_until": vault_until });
    // The random wait is drawn: Ethereum has the burn, and nothing the bridge does can move it.
    if let Some(t) = ready_at {
        v["stage"] = json!(if now < t { "wait" } else { "ready" });
        v["at"] = json!(t.max(now) + PAYOUT_S);
        v["sure"] = json!(true);
        return done(v, keep, now);
    }
    let Some((s, window)) = status.zip(window) else {
        v["stage"] = json!("unread");
        return done(v, keep, now);
    };
    let stage = s["stage"].as_str().unwrap_or("");
    match stage {
        "pending" | "finalizable" => keep["arrival_in_update"] = json!(true),
        "waiting" if keep["arrival_in_update"] == true => {
            keep["arrival_in_update"] = json!(false);
            keep["arrival_cancelled"] = json!(true);
            v["cancelled"] = json!(true);
        }
        _ => {}
    }
    if stage != "recorded" && (s["halted"] == true || s["dispute"] == true) {
        v["stage"] = json!(if s["halted"] == true { "stopped" } else { "paused" });
        return done(v, keep, now);
    }
    let after = vault_delay_s + random_max_s;
    let (name, end, late) = match stage {
        "recorded" => ("recorded", now, false),
        "pending" | "finalizable" => {
            let end = s["finalize_at"].as_u64().unwrap_or(now);
            ("window", end.max(now), end + 3_600 < now)
        }
        _ => {
            v["stage"] = json!("update");
            v["update_after"] = json!(older_pending_until.filter(|&t| t > now));
            return done(v, keep, now);
        }
    };
    if name != "recorded" {
        v["window_end"] = json!(end);
        let window_left = window.min(end.saturating_sub(now));
        let rest = end.saturating_sub(now) - window_left + after;
        v["window_is_most"] = json!(window_left > rest);
    }
    v["stage"] = json!(name);
    v["late"] = json!(late);
    if !late {
        v["at"] = json!(end + after + PAYOUT_S);
    }
    done(v, keep, now)
}

/// A deposit on Ethereum, on its way to LEZ. `stage`: the deposit row's; `readable`: the light client was read;
/// `pace`: how that client keeps up (`guard::light_client_pace`). One that is late or stopped has no fixed time.
pub fn deposit(keep: &mut Value, stage: &str, deposit_time: Option<u64>, readable: bool, pace: &str, random_max_s: u64, claim_after: Option<u64>, now: u64) -> Value {
    if keep["arrival_since"].is_null() {
        keep["arrival_since"] = json!(deposit_time.unwrap_or(now).min(now));
    }
    let mut v = json!({ "stage": stage, "at": null, "sure": false, "ready_at": claim_after, "late": false });
    if let ("waiting" | "claimable", Some(t)) = (stage, claim_after) {
        v["at"] = json!(t.max(now) + PAYOUT_S);
        v["sure"] = json!(true);
    } else if ["included", "finalized"].contains(&stage) && readable && pace != "ok" {
        v["pace"] = json!(pace);
    } else if let ("included" | "finalized", true) = (stage, readable) {
        let due = keep["arrival_since"].as_u64().unwrap_or(now) + ETH_FINAL_S + LIGHT_CLIENT_EVERY_S;
        v["late"] = json!(due + 3_600 < now);
        v["pickup_by"] = json!(due.max(now));
        v["at"] = json!(due.max(now) + random_max_s + PAYOUT_S);
    }
    done(v, keep, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    const H: u64 = 3_600;
    const T: u64 = 1_800_000_000;
    fn st(stage: &str, more: Value) -> Value {
        let mut v = json!({ "stage": stage, "contest_window_s": 24 * H, "halted": false, "dispute": false });
        v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        v
    }
    fn ex(k: &mut Value, s: Option<&Value>, older: Option<u64>, ready: Option<u64>, now: u64) -> Value {
        exit(k, s, older, H, 24 * H, None, ready, now)
    }

    #[test]
    fn a_withdrawal_has_no_time_until_an_update_holds_it() {
        let mut k = json!({});
        // Updates have no fixed times: nobody can know when the next one comes, however long it has been.
        for (h, older) in [(0, None), (10, Some(T + 20 * H)), (100, None)] {
            let a = ex(&mut k, Some(&st("waiting", json!({}))), older, None, T + h * H);
            assert_eq!((a["stage"].as_str(), a["at"].is_null(), a["slipped"].as_bool(), a["window_s"].as_u64()), (Some("update"), true, Some(false), Some(24 * H)), "{a}");
            assert_eq!((a["update_after"].as_u64(), a["vault_delay_s"].as_u64()), (older, Some(H)), "an update without it holds the slot until then");
        }
        // In an update: its 24 h check, the vault's 1 h, up to 24 h random, the payout.
        let b = ex(&mut k, Some(&st("pending", json!({ "finalize_at": T + 134 * H }))), None, None, T + 110 * H);
        assert_eq!((b["stage"].as_str(), b["at"].as_u64(), b["sure"].as_bool(), b["slipped"].as_bool()), (Some("window"), Some(T + 159 * H + PAYOUT_S), Some(false), Some(false)), "{b}");
        assert!(b["was"].is_null(), "no time was said before");
        let c = ex(&mut k, Some(&st("recorded", json!({}))), None, Some(T + 140 * H), T + 134 * H);
        assert_eq!((c["stage"].as_str(), c["at"].as_u64(), c["sure"].as_bool(), c["since"].as_u64()), (Some("wait"), Some(T + 140 * H + PAYOUT_S), Some(true), Some(T)), "{c}");
        assert_eq!((c["was"].as_u64(), c["was_sure"].as_bool(), c["was_seen"].as_u64()), (Some(T + 159 * H + PAYOUT_S), Some(false), Some(T + 110 * H)), "what was said before the jump, as it was shown");
        assert_eq!(ex(&mut k, None, None, Some(T + 140 * H), T + 141 * H)["stage"], "ready");
    }

    #[test]
    fn a_late_or_cancelled_update_moves_the_estimate_and_says_so() {
        let mut k = json!({});
        let pending = |end: u64| st("pending", json!({ "finalize_at": end }));
        let first = T + (24 + 25) * H + PAYOUT_S;
        assert_eq!(ex(&mut k, Some(&pending(T + 24 * H)), None, None, T)["at"], first);
        // The gate now ends the check 30 hours later: a new time, said against the first.
        let moved = ex(&mut k.clone(), Some(&pending(T + 54 * H)), None, None, T + 23 * H);
        assert_eq!((moved["slipped"].as_bool(), moved["late"].as_bool(), moved["at"].as_u64()), (Some(true), Some(false), Some(T + (54 + 25) * H + PAYOUT_S)), "{moved}");
        // Its check is over: for an hour the time creeps on. Then nobody knows when it is finished, so there is no time.
        let on_time = ex(&mut k, Some(&pending(T + 24 * H)), None, None, T + 24 * H);
        assert_eq!((on_time["slipped"].as_bool(), on_time["late"].as_bool()), (Some(false), Some(false)));
        for m in [20, 40, 60] {
            ex(&mut k, Some(&pending(T + 24 * H)), None, None, T + 24 * H + m * 60);
        }
        let late = ex(&mut k, Some(&pending(T + 24 * H)), None, None, T + 30 * H);
        assert_eq!((late["stage"].as_str(), late["slipped"].as_bool(), late["late"].as_bool(), late["at"].is_null()), (Some("window"), Some(false), Some(true), true), "{late}");
        // Finished after all: a time again, and what is quoted is the last one shown, not the last jump.
        let fin = ex(&mut k.clone(), Some(&st("recorded", json!({}))), None, None, T + 40 * H);
        assert_eq!((fin["at"].as_u64(), fin["slipped"].as_bool(), fin["was"].as_u64()), (Some(T + (40 + 25) * H + PAYOUT_S), Some(true), Some(T + (25 + 25) * H + PAYOUT_S)), "{fin}");
        // Read again after a restart: what was kept on disk is enough. Cancelled: no time again, until the next one.
        let mut k: Value = serde_json::from_str(&k.to_string()).unwrap();
        let c = ex(&mut k, Some(&st("waiting", json!({}))), None, None, T + 40 * H);
        assert_eq!((c["cancelled"].as_bool(), c["at"].is_null(), c["slipped"].as_bool(), c["first_at"].as_u64()), (Some(true), true, Some(false), Some(first)), "{c}");
        let n = ex(&mut k, Some(&pending(T + 70 * H)), None, None, T + 46 * H);
        assert_eq!((n["cancelled"].as_bool(), n["slipped"].as_bool(), n["was"].as_u64()), (Some(true), Some(true), Some(T + (25 + 25) * H + PAYOUT_S)), "{n}");
    }

    #[test]
    fn no_estimate_when_the_chain_cant_be_read_or_the_bridge_is_paused() {
        for (s, want) in [(None, "unread"), (Some(st("pending", json!({ "dispute": true, "finalize_at": T }))), "paused"), (Some(st("waiting", json!({ "halted": true }))), "stopped")] {
            let v = ex(&mut json!({}), s.as_ref(), None, None, T);
            assert_eq!((v["stage"].as_str(), v["at"].is_null()), (Some(want), true), "{v}");
        }
        let v = deposit(&mut json!({}), "finalized", Some(T), false, "ok", 48 * H, None, T + H);
        assert!(v["at"].is_null() && v["slipped"] == false, "{v}");
        assert!(deposit(&mut json!({}), "unknown", Some(T), true, "ok", 48 * H, None, T)["at"].is_null());
    }

    #[test]
    fn the_safety_check_is_most_of_the_wait_only_when_it_is() {
        let s = st("pending", json!({ "finalize_at": T + 24 * H }));
        assert_eq!(exit(&mut json!({}), Some(&s), None, 0, H, None, None, T)["window_is_most"], true);
        assert_eq!(exit(&mut json!({}), Some(&s), None, H, 24 * H, None, None, T)["window_is_most"], false);
    }

    #[test]
    fn a_deposit_has_its_own_two_waits() {
        let mut k = json!({});
        let a = deposit(&mut k, "included", Some(T), true, "ok", 48 * H, None, T + 60);
        assert_eq!((a["at"].as_u64(), a["sure"].as_bool()), (Some(T + ETH_FINAL_S + 52 * H + PAYOUT_S), Some(false)));
        let l = deposit(&mut k, "finalized", Some(T), true, "ok", 48 * H, None, T + 9 * H);
        assert_eq!((l["late"].as_bool(), l["slipped"].as_bool()), (Some(true), Some(true)));
        let w = deposit(&mut k, "waiting", Some(T), true, "ok", 48 * H, Some(T + 20 * H), T + 10 * H);
        assert_eq!((w["at"].as_u64(), w["sure"].as_bool(), w["slipped"].as_bool()), (Some(T + 20 * H + PAYOUT_S), Some(true), Some(false)));
    }

    #[test]
    fn a_deposit_has_no_time_while_the_light_client_is_late_or_stopped() {
        for pace in ["late", "stopped"] {
            let mut k = json!({});
            deposit(&mut k, "finalized", Some(T), true, "ok", 48 * H, None, T + H);
            let v = deposit(&mut k, "finalized", Some(T), true, pace, 48 * H, None, T + 9 * H);
            assert_eq!((v["at"].is_null(), v["pickup_by"].is_null(), v["pace"].as_str()), (true, true, Some(pace)), "{v}");
            // Seen already: what the light client does now no longer matters.
            let w = deposit(&mut k, "waiting", Some(T), true, pace, 48 * H, Some(T + 20 * H), T + 10 * H);
            assert_eq!((w["at"].as_u64(), w["pace"].is_null()), (Some(T + 20 * H + PAYOUT_S), true), "{w}");
        }
    }
}
