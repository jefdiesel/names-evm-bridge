// SPDX-License-Identifier: MIT OR Apache-2.0
//! Whether a new deposit could arrive on LEZ: every reason to refuse one, checked BEFORE the
//! person sends anything. A deposit into a bridge that can't be claimed from is money lost or
//! stuck, so anything unread counts as a refusal (fail closed): only a full, healthy read of both
//! sides says yes. Advice only: the vault itself can't enforce it.

use serde_json::{json, Value};

use crate::config::Deployment;
use crate::eth::{self, EthSource, Words};

/// The oldest Ethereum block the light client on LEZ may stand at: it is updated about every
/// 4 h, so past two updates something is wrong. A deployment may set a shorter one (`attest_max_age_s`).
pub const ATTEST_MAX_AGE_S: u64 = 8 * 3600;
/// The RISC Zero verifier releases known to refuse the forged proofs of GHSA-2hwm-f3w3-mqh4. A
/// list, not a minimum: a release nobody here has checked is not a safe one.
const VERIFIER_OK: [&str; 1] = ["3.2.0"];

/// `VERSION()` of the proof verifier behind a vault: `vault.verifier()` is the verifier itself or
/// a gate whose `VERIFIER()` names it. Fixed at deployment, so one good answer is kept for good.
pub fn verifier_version(eth: &dyn EthSource, vault: &[u8; 20]) -> Result<String, String> {
    let mut at = Words(&eth.call(vault, &eth::calldata("verifier()", &[]))?).address(0)?;
    if let Ok(inner) = eth.call(&at, &eth::calldata("VERIFIER()", &[])).and_then(|r| Words(&r).address(0)) {
        at = inner;
    }
    abi_text(&eth.call(&at, &eth::calldata("VERSION()", &[]))?).ok_or_else(|| "the verifier names no version".to_owned())
}

/// A single ABI-encoded `string` return value, at most 32 bytes long.
fn abi_text(raw: &[u8]) -> Option<String> {
    let w = Words(raw);
    if w.u64(0).ok()? != 32 {
        return None;
    }
    let n = usize::try_from(w.u64(1).ok()?).ok().filter(|n| (1..=32).contains(n))?;
    String::from_utf8(raw.get(64..64 + n)?.to_vec()).ok()
}

/// Slots of one sync committee period, and seconds of a slot: the same on mainnet and every public testnet.
const PERIOD_SLOTS: u64 = 8_192;
const SLOT_S: u64 = 12;

/// How the light client on LEZ keeps up with Ethereum: `"ok"`, `"late"` (no update for longer than
/// [`ATTEST_MAX_AGE_S`]) or `"stopped"`: Ethereum's signers have changed and it never learned who the new
/// ones are, so no ordinary update can move it. That is known at once, long before it counts as late.
pub fn light_client_pace(slot: Option<u64>, next_committee_known: Option<bool>, age_s: u64) -> &'static str {
    let period = |s: u64| s / PERIOD_SLOTS;
    if next_committee_known == Some(false) && slot.is_some_and(|s| period(s + age_s / SLOT_S) > period(s)) {
        "stopped"
    } else if age_s > ATTEST_MAX_AGE_S {
        "late"
    } else {
        "ok"
    }
}

/// Seconds until Ethereum's signers change, if that is within a day and the light client doesn't know the new ones
/// yet. If it doesn't learn them in time it stops (above), and a deposit made now may wait a day or longer.
pub fn signers_change_in_s(slot: Option<u64>, next_committee_known: Option<bool>, age_s: u64) -> Option<u64> {
    let slot = slot.filter(|_| next_committee_known == Some(false))?;
    let left = ((slot / PERIOD_SLOTS + 1) * PERIOD_SLOTS).checked_sub(slot + age_s / SLOT_S)? * SLOT_S;
    (1..=86_400).contains(&left).then_some(left)
}

/// When a waiting deposit may be seen: the words for a light client's pace.
pub fn pace_text(pace: &str, age_s: u64) -> String {
    match pace {
        "stopped" => "it has stopped until the people who run this bridge bring it up to date; your deposit waits in the vault".to_owned(),
        "late" => format!("it usually updates every 4 h, but the last time was {} ago", crate::util::duration_text(age_s)),
        _ => EVERY_4_H.to_owned(),
    }
}
pub const EVERY_4_H: &str = "it updates about every 4 h";

/// Puts a light client's pace on a waiting deposit's row, in place of the usual "every 4 h".
pub fn say_pace(row: &mut Value, pace: &str, age_s: u64) {
    if pace == "ok" || !row["light_client"]["waiting_for_block"].is_u64() {
        return;
    }
    let words = pace_text(pace, age_s);
    row["light_client"]["pace"] = json!(pace);
    row["light_client"]["pace_text"] = json!(words);
    let say = |v: &mut Value| {
        if let Some(t) = v.as_str() {
            *v = json!(t.replace(EVERY_4_H, &words));
        }
    };
    for k in ["stage_text", "text"] {
        if row[k].is_string() {
            say(&mut row[k]);
        }
    }
    for step in row["timeline"].as_array_mut().into_iter().flatten() {
        if step["detail"].is_string() {
            say(&mut step["detail"]);
        }
    }
}

fn no(code: &str, text: impl Into<String>, retry: bool) -> Value {
    json!({ "ok": false, "code": code, "text": text.into(), "retry": retry })
}

/// How far ahead of now the light client's block may be before the answer makes no sense.
const MAX_ANCHOR_AHEAD_S: u64 = 300;

/// The rule every part of the bridge shares: a status to its code, and only `"ok"` lets a deposit
/// through. The deposit page and the operator's health check have the same rule, all tested on the
/// same cases (`testdata/bridge-health.json`): a fact that is missing or odd is a refusal.
pub fn judge(s: &Value) -> &'static str {
    let is_id = |v: &Value| v.as_str().and_then(|t| t.strip_prefix("0x")).is_some_and(|t| t.len() == 64 && t.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
    let time = |v: &Value| v.as_u64().filter(|t| (1..1 << 53).contains(t));
    if !s.is_object() {
        return "unknown";
    }
    if s["closed"].as_str().is_some_and(|t| !t.is_empty()) || s["closed"] == true {
        return "closed";
    }
    let (ver, gate, vault, lez, lc) = (&s["verifier"], &s["gate"], &s["vault"], &s["lez"], &s["light_client"]);
    let (Some(now), Some(v)) = (time(&s["now"]), ver["version"].as_str()) else { return "unknown" };
    let flags = [&gate["halted"], &gate["usable"], &gate["dead"], &gate["disputed"], &vault["deposits_frozen"], &vault["token_frozen"]];
    if flags.iter().any(|f| !f.is_boolean()) || !is_id(&vault["cfg_id"]) {
        return "unknown";
    }
    if !VERIFIER_OK.contains(&v) {
        return "verifier-unsafe";
    }
    if gate["halted"] == true || gate["usable"] != true || gate["dead"] == true || gate["disputed"] == true {
        return "gate-stopped";
    }
    if vault["deposits_frozen"] == true || vault["token_frozen"] == true {
        return "deposits-frozen";
    }
    if !lez.is_object() || !lc.is_object() {
        return "lez-unreachable";
    }
    let flags = [&lez["mint_frozen"], &lez["wound_down"], &lez["token_registered"], &lez["token_mint_frozen"]];
    if flags.iter().any(|f| !f.is_boolean()) || !lez["root_source"].is_string() || !is_id(&lez["cfg_id"]) || !is_id(&lc["instance"]) {
        return "unknown";
    }
    let Some(anchor) = time(&lc["anchor_time"]) else { return "unknown" };
    if lez["root_source"] != "attest" {
        return "wrong-bridge";
    }
    if !is_id(&lez["attest_instance"]) {
        return "unknown";
    }
    if lez["cfg_id"] != vault["cfg_id"] || lez["token_registered"] != true || lez["attest_instance"] != lc["instance"] {
        return "wrong-bridge";
    }
    if lez["wound_down"] == true {
        return "wound-down";
    }
    if lez["mint_frozen"] == true || lez["token_mint_frozen"] == true {
        return "mint-frozen";
    }
    if anchor > now + MAX_ANCHOR_AHEAD_S {
        return "unknown";
    }
    if now.saturating_sub(anchor) > ATTEST_MAX_AGE_S {
        return "light-client-old";
    }
    "ok"
}

/// What [`judge`] takes, from the registry reply. The token's own flags are [`refusal`]'s: here
/// they count as fine, so the answer is about the bridge.
fn status(d: &Deployment, reg: &Value, verifier: &Result<String, String>) -> Value {
    let (vault, lez, gate, lc) = (&reg["vault"], &reg["lez"], &reg["vault"]["committee_gate"], &reg["attestation"]);
    let lower = |v: &Value| v.as_str().map(str::to_ascii_lowercase);
    let source = &lez["root_source"];
    json!({
        "closed": d.closed,
        "now": reg["as_of"].as_u64().map(|ms| ms / 1000),
        "verifier": { "version": verifier.as_ref().ok() },
        "gate": { "halted": gate["halted"], "usable": gate["usable"], "dead": gate["dead"], "disputed": gate.is_object().then(|| gate["dispute"].is_object()) },
        "vault": { "cfg_id": lower(&vault["cfg_id"]), "deposits_frozen": vault["deposits_frozen"], "token_frozen": false },
        "lez": lez.is_object().then(|| json!({
            "cfg_id": lower(&lez["cfg_id"]), "mint_frozen": lez["mint_frozen"], "wound_down": lez["wound_down"],
            "root_source": if source["kind"] == "rfp-021" { json!("attest") } else { source["kind"].clone() },
            "attest_instance": lower(&source["instance"]), "token_registered": true, "token_mint_frozen": false,
        })),
        "light_client": lc.is_object().then(|| json!({ "instance": lower(&lc["instance"]), "anchor_time": lc["anchor_time"] })),
    })
}

/// The registry's words for a vault address with no contract behind it.
pub const NO_VAULT: &str = "there is no contract at the vault's address";

fn problem(reg: &Value, words: &str) -> bool {
    reg["problems"].as_array().is_some_and(|p| p.iter().any(|t| t.as_str().is_some_and(|t| t.contains(words))))
}

/// `{ok: true}` or `{ok: false, code, text, retry}` from the registry reply (`shape_registry`) and
/// the verifier's version. `retry`: a passing outage, worth asking again.
pub fn deposits_open(d: &Deployment, reg: &Value, verifier: &Result<String, String>) -> Value {
    if !d.closed.is_empty() {
        return no("closed", format!("This bridge is closed: {} Don't send anything to it.", d.closed), false);
    }
    let transient = reg["problems_transient"] == true;
    let (vault, lez) = (&reg["vault"], &reg["lez"]);
    if !vault.is_object() {
        if problem(reg, NO_VAULT) {
            return no("no_vault", "There is no bridge vault at this address on Ethereum, so a deposit would be lost. Check the bridge and the network in Settings.", false);
        }
        return no("ethereum_unread", "The bridge's vault on Ethereum can't be read right now, so this app can't tell if a deposit would arrive. Nothing was sent; try again later.", transient);
    }
    if !lez.is_object() {
        // LEZ answered, and the bridge isn't there: another network, or this one was reset.
        if problem(reg, "there is no bridge Config") {
            return no("no_bridge", "This bridge isn't on the Logos network this app reaches: it may be another network, or it was reset. Check the network in Settings. Nothing was sent.", false);
        }
        return no("lez_unreachable", "Logos doesn't answer right now, so a deposit couldn't be claimed there. Nothing was sent; try again later.", transient);
    }
    if vault["cfg_id_matches"] != true || lez["cfg_id_matches"] != true {
        return no("wrong_bridge", "The two sides of this bridge don't belong together, so a deposit could not be claimed. Choose another bridge in Settings.", false);
    }
    if vault["deposits_frozen"] != false {
        return no("deposits_frozen", "Deposits are frozen on Ethereum right now; the vault would refuse them.", false);
    }
    if lez["wound_down"] == true {
        return no("wound_down", "This bridge is winding down: Logos takes no more claims, so a new deposit would be stuck. You can still move tokens back to Ethereum.", false);
    }
    if lez["mint_frozen"] != false {
        return no("mint_frozen", "Claims are paused on Logos right now, so a new deposit couldn't be claimed. Try again when they are open.", false);
    }
    if !d.attest_program.is_empty() {
        let Some(age) = reg["attestation"]["anchor_age_s"].as_u64().filter(|_| reg["attestation"]["anchor_recorded"] != false) else {
            return no("light_client_unread", "Logos's view of Ethereum can't be read right now, so this app can't tell if a deposit would arrive. Nothing was sent; try again later.", transient);
        };
        if reg["attestation"]["pace"] == "stopped" {
            return no(
                "light_client_stopped",
                "Logos lost track of Ethereum and can't see new deposits until the people who run this bridge bring it up to date. A deposit made now couldn't be claimed until then, so please wait.",
                false,
            );
        }
        let max = d.attest_max_age_s.unwrap_or(ATTEST_MAX_AGE_S).min(ATTEST_MAX_AGE_S);
        if age > max {
            return no(
                "light_client_stale",
                format!(
                    "Logos last heard from Ethereum {} ago, and usually does every 4 h. A deposit made now couldn't be claimed until that is fixed, so please wait.",
                    crate::util::duration_text(age)
                ),
                false,
            );
        }
    }
    if d.release != "never" {
        let gate = &vault["committee_gate"];
        if gate.is_object() {
            if gate["halted"] != false || gate["usable"] != true || gate["dead"] == true {
                return no("gate_stopped", "This bridge's updates have stopped on Ethereum, so tokens moved to Logos couldn't come back. New deposits are off.", false);
            }
            if gate["dispute"].is_object() {
                return no("gate_disputed", "This bridge's updates are paused while a dispute is checked. Please wait until it is settled.", false);
            }
        } else if reg["gate_unread"] == true {
            return no("gate_unread", "The bridge's withdrawal checks can't be read right now, so this app can't tell if tokens could come back. Nothing was sent; try again later.", transient);
        }
        match verifier.as_ref() {
            Ok(v) if VERIFIER_OK.contains(&v.as_str()) => {}
            Ok(text) => {
                return no("old_verifier", format!("This bridge checks proofs with RISC Zero {text}, which this app doesn't know to be safe. New deposits are off; use a newer bridge."), false);
            }
            Err(_) => return no("verifier_unread", "The bridge's proof checker can't be read right now, so this app can't tell if it is safe. Nothing was sent; try again later.", true),
        }
    }
    // The words above name the usual reasons; this shared rule has the last say.
    match judge(&status(d, reg, verifier)) {
        "ok" => json!({ "ok": true, "code": null, "text": null, "retry": false }),
        "wrong-bridge" => no("wrong_bridge", "The two sides of this bridge don't belong together, so a deposit could not be claimed. Choose another bridge in Settings.", false),
        _ => no("unknown", "This app can't tell if a deposit would arrive, so it makes none. Nothing was sent; try again later.", true),
    }
}

/// The refusal of a deposit of `row` (a registry token row), or `None` when it may go on.
pub fn refusal(open: &Value, row: &Value) -> Option<String> {
    if open["ok"] != true {
        return Some(open["text"].as_str().unwrap_or("This app can't tell if a deposit would arrive, so it makes none.").to_owned());
    }
    let sym = row["symbol"].as_str().unwrap_or("this token");
    if row["registered"] != true || row["lez_registered"] != true {
        return Some(format!("{sym} isn't set up on both sides of this bridge, so a deposit couldn't be claimed."));
    }
    if row["freeze"]["eth_deposits"] != false {
        return Some(format!("Deposits of {sym} are frozen on Ethereum right now; the vault would refuse them."));
    }
    if row["freeze"]["lez_mint"] != false {
        return Some(format!("Claims of {sym} are paused on Logos right now, so a new deposit couldn't be claimed."));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases the deposit page and the operator's check are tested on, unchanged.
    #[test]
    fn the_shared_deposit_rule_holds_on_every_shared_case() {
        let v: Value = serde_json::from_str(include_str!("../testdata/bridge-health.json")).unwrap();
        assert_eq!(v["limits"]["max_anchor_age_seconds"], ATTEST_MAX_AGE_S);
        assert_eq!(v["limits"]["max_anchor_ahead_seconds"], MAX_ANCHOR_AHEAD_S);
        assert_eq!(v["limits"]["verifier_versions_ok"], json!(VERIFIER_OK));
        let cases = v["cases"].as_array().unwrap();
        assert!(cases.len() >= 49, "{}", cases.len());
        for c in cases {
            let mut s = v["healthy"].clone();
            for (path, val) in c["set"].as_object().unwrap() {
                let missing = val["missing"] == true;
                if path.is_empty() {
                    s = if missing { Value::Null } else { val.clone() };
                    continue;
                }
                let mut at = &mut s;
                let keys: Vec<&str> = path.split('.').collect();
                for k in &keys[..keys.len() - 1] {
                    at = &mut at[*k];
                }
                let last = keys[keys.len() - 1];
                if missing { at.as_object_mut().unwrap().remove(last); } else { at[last] = val.clone(); }
            }
            let got = judge(&s);
            assert_eq!(got, c["code"].as_str().unwrap(), "{}", c["name"]);
            assert_eq!(got == "ok", c["ok"] == true, "{}", c["name"]);
        }
    }

    #[test]
    fn an_address_without_a_vault_is_said_plainly_and_never_as_an_outage() {
        let mut d = crate::config::default_deployment();
        d.closed.clear();
        let reg = json!({ "vault": null, "problems": [format!("Ethereum vault: {NO_VAULT}")], "problems_transient": false });
        let r = deposits_open(&d, &reg, &Ok("3.2.0".into()));
        assert_eq!((r["ok"].clone(), r["code"].clone(), r["retry"].clone()), (json!(false), json!("no_vault"), json!(false)));
        let out = json!({ "vault": null, "problems": ["Ethereum vault: timeout"], "problems_transient": true });
        assert_eq!(deposits_open(&d, &out, &Ok("3.2.0".into()))["code"], "ethereum_unread");
    }

    /// The real store of the public testnet on 2026-12-30: updated 7 h before, its period over, the next committee unknown.
    #[test]
    fn a_light_client_that_lost_track_is_known_before_it_is_late() {
        let slot = Some(11_910_656);
        assert_eq!(light_client_pace(slot, Some(false), 25_159), "stopped");
        assert_eq!(light_client_pace(slot, Some(false), 511 * 12), "ok", "its period still runs");
        assert_eq!(light_client_pace(slot, Some(false), 512 * 12), "stopped");
        for known in [Some(true), None] {
            assert_eq!(light_client_pace(slot, known, 25_159), "ok");
            assert_eq!(light_client_pace(slot, known, ATTEST_MAX_AGE_S + 1), "late");
        }
        assert_eq!(light_client_pace(None, Some(false), 60), "ok");

        // The day before, a deposit may wait: said from 24 h before the change until the moment the client counts as stopped.
        assert_eq!(signers_change_in_s(slot, Some(false), 60), Some(507 * 12));
        assert_eq!(signers_change_in_s(slot, Some(false), 511 * 12 + 11), Some(12));
        assert_eq!(signers_change_in_s(slot, Some(false), 512 * 12), None);
        assert_eq!(signers_change_in_s(Some(11_911_168 - 7_200), Some(false), 0), Some(86_400));
        assert_eq!(signers_change_in_s(Some(11_911_168 - 7_201), Some(false), 0), None, "more than a day away");
        for known in [Some(true), None] {
            assert_eq!(signers_change_in_s(slot, known, 60), None);
        }
        assert_eq!(signers_change_in_s(None, Some(false), 60), None);

        let row = json!({ "stage_text": format!("Final; {EVERY_4_H}."), "timeline": [{ "detail": format!("waiting ({EVERY_4_H})") }, { "label": "x" }], "light_client": { "waiting_for_block": 5 } });
        for (pace, want) in [("stopped", "has stopped"), ("late", "the last time was 9 h ago")] {
            let mut r = row.clone();
            say_pace(&mut r, pace, 9 * 3600);
            for t in [&r["stage_text"], &r["timeline"][0]["detail"], &r["light_client"]["pace_text"]] {
                assert!(t.as_str().unwrap().contains(want) && !t.as_str().unwrap().contains(EVERY_4_H), "{r}");
            }
            assert!(r["text"].is_null() && r["timeline"][1]["detail"].is_null(), "{r}");
        }
        let mut same = row.clone();
        say_pace(&mut same, "ok", 60);
        assert_eq!(same, row);
    }
}
