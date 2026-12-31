// SPDX-License-Identifier: MIT OR Apache-2.0
//! `receive_claim_plan(id, options)`: a private receive's claim time, in the shape the Names app's
//! claim page reads (feature `claim_delay`). The time itself is `delay.rs`'s, drawn once per deposit
//! and kept with it: nothing is drawn or stored a second way here. No chain read, no wallet call.
//!
//! - A public-account receive has no wait to show: its claim publishes the deposit's secret.
//! - `{"now": true}` records the choice to claim early, `{"now": false}` takes it back while the
//!   receive is unclaimed; the drawn time stays either way.

use crate::delay::{self, CLAIM_DELAY_MAX_S, CLAIM_DELAY_MIN_S};
use crate::Bridge;
use serde_json::{json, Value};

const PUBLIC_WHY: &str = "No wait for a public account: its claim publishes the deposit's secret, which shows which deposit it is whenever it is claimed.";
const ON_TEXT: &str = "A random wait of 1 to 48 hours before the claim, so the claim's timing doesn't show which deposit is yours.";
const NOW_TEXT: &str = "You chose to claim now: the claim is easier to match to your deposit by its timing.";
const CLAIMED_TEXT: &str = "Claimed: there is nothing left to wait for.";
const PENDING_TEXT: &str = "The claim time is chosen when the deposit can be claimed.";

/// `{id, delay: "on" | "off" | "pending", why, text, now, due, claim_at, planned_claim_at, chose_now_at,
/// …}`, times in Unix seconds. `why`: "private" (on), "public", "claimed", "chose_now" (off),
/// "not_claimable" (pending: no time drawn yet).
fn view(id: &str, row: &Value, now_s: u64) -> Value {
    let ready = row["claim_after"].as_u64().filter(|t| *t > 0);
    let chose = row["claim_early"] == true;
    let public = row["account_kind"] == "public";
    let (delay, why, text) = if public {
        ("off", "public", PUBLIC_WHY)
    } else if row["claimed"] == true || row["receive"]["stage"] == "claimed" {
        ("off", "claimed", CLAIMED_TEXT)
    } else if ready.is_none() {
        ("pending", "not_claimable", PENDING_TEXT)
    } else if chose {
        ("off", "chose_now", NOW_TEXT)
    } else {
        ("on", "private", ON_TEXT)
    };
    let shown = ready.filter(|_| !public);
    let at = row["claim_early_at"].as_u64().filter(|_| chose);
    json!({
        "id": id, "delay": delay, "why": why, "text": text, "now": now_s,
        "due": delay == "on" && shown.is_some_and(|t| now_s >= t),
        "claim_at": if chose { at.or(shown) } else { shown }, "planned_claim_at": if chose { shown } else { None }, "chose_now_at": at,
        "seen_claimable_at": null, "delay_s": null, "min_s": CLAIM_DELAY_MIN_S, "max_s": CLAIM_DELAY_MAX_S,
    })
}

impl Bridge {
    pub(crate) fn receive_claim_plan_now(&mut self, id: &str, options: &Value) -> Result<Value, String> {
        if id.is_empty() {
            return Err("give a deposit id (from receives())".to_owned());
        }
        let store = self.store();
        let row = store.deposit(id)?;
        let now_s = delay::now_s();
        if row["account_kind"] == "public" || row["claimed"] == true || row["receive"]["stage"] == "claimed" {
            return Ok(view(id, &row, now_s));
        }
        let claimable = row["receive"]["stage"] == "claimable";
        if claimable {
            delay::ensure_deposit_claim_after(&store, id, now_s)?;
        }
        if options["now"] == true {
            // "Claim now" stored before the deposit arrived would give it no wait at all.
            if !claimable && row["claim_after"].as_u64().is_none_or(|t| t == 0) {
                return Err("this deposit can't be claimed yet, so there is no claim time to skip".to_owned());
            }
            if row["claim_early"] != true {
                delay::record_deposit_claim_early(&store, id, now_s)?;
            }
        } else if options["now"] == false && row["claim_early"] == true {
            delay::forget_deposit_claim_early(&store, id)?;
        }
        Ok(view(id, &store.deposit(id)?, now_s))
    }
}
