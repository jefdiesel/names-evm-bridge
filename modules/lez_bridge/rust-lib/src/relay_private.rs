//! The bridge's relay pays a private claim's fee: a person with no LEZ at all can claim.
//!
//! The Names Wallet proves the claim with the relay's payer as its only public signer, declares no fee, sends nothing
//! and gives the proven claim back (`propose_private_relayed_call`, see `modules/NAMES-RELAY-CLAIM.md`: a wallet has
//! to offer it). This module hands it to the relay (`bridge_relayPrivateClaim`), which checks it, adds its own nonce
//! and fee, and sends it. The recipient is inside the proof: the relay can refuse or delay a claim, never redirect it.
//!
//! The proof says nothing about nonce or fee, so a busy, lost or restarted try sends the same bytes again. They stay in
//! `<data>/relay-claims/` until the claim is in a block. What the relay learns beyond the chain: this computer's
//! network address and the time.

use crate::lez::{self, LezRpc, Problem, Relayed};
use crate::{retry, util, wallet, Bridge};
use serde_json::{json, Value};
use std::path::PathBuf;

/// The wallet's method (asked directly: Names lists no features to other apps).
pub const METHOD: &str = "propose_private_relayed_call";
/// A proven claim is about 240 KB; the relay takes 300,000 bytes.
const MAX_PROOF_BYTES: usize = 300_000;
/// Tries that got a "busy" or no answer before the person is asked again (the proof stays).
const MAX_TRIES: u64 = 40;

/// What the relay says about private claims of this bridge.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub payer: String,
    pub zone_id: Option<String>,
    pub max_fee: u128,
    /// Why it would turn a claim away now, in its own words.
    pub closed: Option<String>,
}

/// The relay's offer, or `None`: no relay here, one for another bridge, or one that pays no private claims.
pub fn offer(rpc: &dyn LezRpc, bridge: &str) -> Result<Option<Offer>, Problem> {
    let v = match rpc.call("bridge_relayInfo", json!([bridge])) {
        Ok(v) => v,
        Err(p) if retry::is_lez_outage(&p) => return Err(p),
        Err(_) => return Ok(None),
    };
    if v["private_claims"] != true || v["bridge"].as_str() != Some(bridge) {
        return Ok(None);
    }
    let Ok(info) = lez::parse_relay_info(&v) else { return Ok(None) };
    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).take(200).collect::<String>();
    Ok(Some(Offer {
        payer: info.payer,
        zone_id: v["zone_id"].as_str().map(clean),
        max_fee: info.max_fee,
        closed: v["private_closed"].as_str().map(clean),
    }))
}

/// Hands the relay a proven claim. Safe to repeat with the same bytes.
fn post(rpc: &dyn LezRpc, tx_hex: &str, bridge: &str) -> Result<Relayed, Problem> {
    lez::relay_answer(&rpc.call("bridge_relayPrivateClaim", json!([tx_hex, false, bridge]))?)
}

/// A proven claim, kept until it is in a block. Nothing in it is secret (it is what the block shows).
pub(crate) struct Kept {
    pub payer: String,
    pub nullifier: String,
    tx: String,
}

fn proof_name(id: &str) -> String {
    format!("{}.json", id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>())
}

/// One wait for a proof's next try: `(status for the job, note)`.
type Step = (Value, Option<String>);

impl Bridge {
    fn relay_proof_path(&self, deposit: &str) -> PathBuf {
        self.data.join("relay-claims").join(proof_name(deposit))
    }

    pub(crate) fn relay_proof(&self, deposit: &str) -> Option<Kept> {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(self.relay_proof_path(deposit)).ok()?).ok()?;
        let s = |k: &str| v[k].as_str().map(str::to_owned);
        Some(Kept { payer: s("payer")?, nullifier: s("nullifier")?, tx: s("tx").filter(|t| good_proof(t))? })
    }

    pub(crate) fn forget_relay_proof(&self, deposit: &str) {
        let _ = std::fs::remove_file(self.relay_proof_path(deposit));
    }

    /// For `claim_plan`: may the relay pay, and with what words. `Null` when there is nothing to say.
    pub(crate) fn relay_pays_view(&self, deposit: &str) -> Value {
        let d = self.deployment();
        let Some(o) = self.lez_read_rpc_for(d).ok().and_then(|rpc| offer(rpc.as_ref(), &d.bridge_program).ok().flatten()) else { return Value::Null };
        let kept = self.relay_proof(deposit).is_some_and(|k| k.payer == o.payer);
        let wallet_can = kept || wallet::takes_method(METHOD);
        json!({
            "available": wallet_can && o.closed.is_none(),
            "wallet_can": wallet_can,
            "closed": o.closed,
            "payer": o.payer,
            "kept_proof": kept,
            "text": "The bridge's relay pays the fee, so you need no LEZ. It can't change where the tokens go.",
            "leaks": "The relay sees your network address and the time. Everybody sees that a relay paid, not for whom.",
            "why_not": if !wallet_can { Value::from("Your Names Wallet can't hand a claim to a relay yet.") } else { o.closed.map_or(Value::Null, |c| Value::from(format!("The bridge's relay takes no claims right now: {c}."))) },
        })
    }

    /// The relay to prove for, before the wallet is asked: its refusal now must not cost a proof of minutes.
    pub(crate) fn relay_for_claim(&self) -> Result<Offer, String> {
        let d = self.deployment();
        let rpc = self.lez_read_rpc_for(d)?;
        let o = offer(rpc.as_ref(), &d.bridge_program)
            .map_err(|_| "Logos is not answering right now; try again shortly. Nothing was proposed.".to_owned())?
            .ok_or("This bridge has no relay that pays for private claims. Nothing was proposed.")?;
        if let Some(why) = &o.closed {
            return Err(format!("The bridge's relay takes no claims right now: {why}. Nothing was proposed or proven."));
        }
        Ok(o)
    }

    /// The call the wallet proves: as built, but nobody inside the proof pays.
    pub(crate) fn relayed_private_call(call: &Value, o: &Offer) -> Value {
        let mut c = call.clone();
        c["fee_payer"] = Value::from("relay");
        c["relay"] = json!({ "payer": o.payer, "zone_id": o.zone_id });
        c["declared"]["max_fee"] = Value::from("0");
        c
    }

    /// The relay part of a wallet job's record.
    pub(crate) fn relay_record(&self, o: &Offer, nullifier: &str) -> Value {
        json!({ "payer": o.payer, "bridge": self.deployment().bridge_program, "nullifier": nullifier, "tries": 0, "next_try": null, "proven": false, "reused": false, "error": null })
    }

    /// Moves a relayed claim on after the wallet made its proof (or from a kept one): the job's status as the wallet's
    /// own answers look, and what to say. The relay's transaction is then followed like any other (`sent_tx`).
    pub(crate) fn relay_private_step(&self, rec: &mut Value, status: &Value) -> Step {
        let deposit = rec["subject"].as_str().unwrap_or_default().to_owned();
        let job = rec["id"].as_str().unwrap_or_default().to_owned();
        let running = |note: &str| (json!({ "state": "running", "phase": "submit" }), Some(note.to_owned()));
        const CHECKING: &str = "The bridge's relay checks the claim, pays the fee and sends it.";
        if let Some(tx) = status["transaction"].as_str() {
            let tx = tx.trim_start_matches("0x");
            if !good_proof(tx) {
                return refused(rec, "The Names Wallet gave back something that is not a proven claim. Nothing was sent.".to_owned());
            }
            if rec["relay"]["proven"] != true {
                let path = self.relay_proof_path(&deposit);
                let kept = json!({ "payer": rec["relay"]["payer"], "nullifier": rec["relay"]["nullifier"], "tx": tx }).to_string();
                if let Err(e) = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| util::write_private(&path, kept.as_bytes())) {
                    return refused(rec, format!("The proof can't be kept on this computer ({e}), so it was not sent."));
                }
                rec["relay"]["proven"] = Value::from(true);
            }
        }
        let Some(proof) = self.relay_proof(&deposit).map(|k| k.tx) else {
            return refused(rec, "The proof is no longer on this computer, and nothing was sent. Claim again to make a new one.".to_owned());
        };
        let now = retry::clock::now_ms();
        match crate::relayed::post_take(&job) {
            Some(None) => return running(CHECKING),
            Some(Some(outcome)) => {
                let wait = |rec: &mut Value, after: Option<u64>, note: &str| {
                    let tries = rec["relay"]["tries"].as_u64().unwrap_or(0) + 1;
                    rec["relay"]["tries"] = Value::from(tries);
                    if tries >= MAX_TRIES {
                        return refused(rec, "The bridge's relay did not take the claim. The proof is kept: claim again and the same proof is used.".to_owned());
                    }
                    let ms = retry::backoff_ms(u32::try_from(tries).unwrap_or(u32::MAX), after);
                    rec["relay"]["next_try"] = Value::from(now + ms);
                    running(note)
                };
                return match outcome {
                    Ok(Relayed::Submitted(hash)) => {
                        rec["sent_tx"] = Value::from(hash);
                        rec["sent_at"] = Value::from(now);
                        (json!({ "state": "running", "phase": "confirm", "tx": rec["sent_tx"] }), Some(crate::jobs::WAITING_FOR_BLOCK_NOTE.to_owned()))
                    }
                    Ok(Relayed::Refused { retry: true, .. }) => wait(rec, None, "The bridge's relay is busy with another claim. The same proof is sent again shortly; nothing to press."),
                    Ok(Relayed::Refused { reason, .. }) => {
                        // A proof made earlier that the relay no longer takes has aged: the next try makes a new one.
                        // "Try later" answers (a cap, its funds) leave it good.
                        let later = ["later", "cap", "funds", "24 h"].iter().any(|w| reason.contains(w));
                        let kept = if rec["relay"]["reused"] == true && !later {
                            self.forget_relay_proof(&deposit);
                            "Claim again to make a new proof."
                        } else {
                            "The proof is kept: claim again and the same proof is used."
                        };
                        refused(rec, format!("The bridge's relay did not take the claim: {}. Your deposit is untouched. {kept}", reason.trim_end_matches('.')))
                    }
                    // It may have been sent: from here on a refusal doesn't prove that nobody saw this claim.
                    Err(p) => {
                        rec["relay"]["unsure"] = Value::from(true);
                        wait(rec, p.retry_after, "The bridge's relay did not answer. The same proof is sent again shortly; it can't be claimed twice.")
                    }
                };
            }
            None => {}
        }
        if rec["relay"]["next_try"].as_u64().is_some_and(|t| now < t) {
            return running("The bridge's relay is busy or did not answer. The same proof is sent again shortly; nothing to press.");
        }
        let bridge = rec["relay"]["bridge"].as_str().unwrap_or_default().to_owned();
        let Ok(rpc) = self.lez_read_rpc_for(self.deployment()) else { return running(CHECKING) };
        // An earlier try whose answer was lost may be in a block already.
        if let (Ok(b), Ok(nf)) = (util::lez_account(&bridge), util::hex32(rec["relay"]["nullifier"].as_str().unwrap_or_default())) {
            match lez::bridge_pda_used(rpc.as_ref(), &b, &lez::nullifier_seed(&nf)) {
                Ok(true) => {
                    self.forget_relay_proof(&deposit);
                    return (json!({ "state": "done", "phase": "done" }), None);
                }
                Ok(false) => {}
                Err(p) => return running(&retry::plain_outage_note(retry::LEZ_NETWORK, p.retry_after)),
            }
        }
        if self.relayed.rpc_override.is_some() {
            crate::relayed::post_put(&job, Some(post(rpc.as_ref(), &proof, &bridge))); // tests: in this thread
            return running(CHECKING);
        }
        crate::relayed::post_put(&job, None);
        std::thread::spawn(move || {
            let answer = post(rpc.as_ref(), &proof, &bridge);
            crate::relayed::post_put(&job, Some(answer));
        });
        running(CHECKING)
    }
}

/// The job ended without a claim; the words are the relay's or this module's, not the wallet's.
fn refused(rec: &mut Value, why: String) -> Step {
    rec["relay"]["error"] = Value::from(why.clone());
    (json!({ "state": "failed", "phase": "submit", "error": why }), None)
}

fn good_proof(s: &str) -> bool {
    !s.is_empty() && s.len() % 2 == 0 && s.len() <= 2 * MAX_PROOF_BYTES && s.bytes().all(|b| b.is_ascii_hexdigit())
}
