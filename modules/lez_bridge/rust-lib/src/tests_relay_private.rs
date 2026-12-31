//! The bridge's relay pays a private claim (`relay_private.rs`), over a real v8 deposit, proof and call.

use crate::lez;
use crate::relay_private::METHOD;
use crate::retry::clock::FakeClock;
use crate::tests_r9::{private_world, reopen, PrivateWorld};
use crate::wallet::stand_in;
use crate::LezBridgeModule;
use serde_json::{json, Value};

fn ok(s: &str) -> Value {
    let v: Value = serde_json::from_str(s).unwrap();
    assert_eq!(v["success"], true, "{v}");
    v["value"].clone()
}

fn err(s: &str) -> String {
    let v: Value = serde_json::from_str(s).unwrap();
    assert_eq!(v["success"], false, "{v}");
    v["error"].as_str().unwrap_or_default().to_owned()
}

const PAYER: &str = "11111111111111111111111111111117";

fn info(w: &PrivateWorld, closed: Value) -> Value {
    json!({ "payer": PAYER, "max_gas": 2000000, "max_fee": "4000", "bridge": w.b.deployment().bridge_program, "private_claims": true, "private_closed": closed, "zone_id": "zone-1" })
}

/// A bridge that pays no fees itself, its relay on, the deposit's wait over.
fn world(name: &str) -> (PrivateWorld, FakeClock) {
    stand_in::reset();
    let clock = FakeClock::new(1_750_250_000_000);
    let mut w = private_world(name, 0);
    let i = info(&w, Value::Null);
    *w.lez.relay_info.lock().unwrap() = Some(i);
    let plan = ok(&w.b.claim_plan(w.dep_id.clone()));
    assert_eq!(plan["ok"], true, "{plan}");
    clock.advance_s(plan["claim_after"].as_u64().expect("the wait is drawn").saturating_sub(crate::delay::now_s()) + 1);
    stand_in::answer(METHOD, json!({ "request": "req-relay", "state": "pending" }));
    (w, clock)
}

fn answer(w: &PrivateWorld, v: Value) {
    w.lez.relay_answers.lock().unwrap().push(Ok(v));
}

fn poll(w: &mut PrivateWorld, job: &Value) -> Value {
    ok(&w.b.job(job["id"].as_str().unwrap().into()))
}

#[test]
fn the_relay_pays_a_first_claim_and_the_wallet_never_sends_it() {
    let (mut w, clock) = world("relay-first-claim");
    let plan = ok(&w.b.claim_plan(w.dep_id.clone()));
    assert_eq!(plan["relay_pays"]["available"], true, "{plan}");
    assert!(plan["relay_pays"]["leaks"].as_str().unwrap().contains("network address"), "said before the claim: {plan}");

    let job = ok(&w.b.claim(w.dep_id.clone(), json!({ "relay": true }).to_string()));
    assert_eq!(job["state"], "running", "{job}");
    assert_eq!(stand_in::count("propose_private_call"), 0, "the wallet's own sending way is not used");
    let asked: Vec<_> = stand_in::asked().into_iter().filter(|(m, a)| m == METHOD && a[1] != "").collect();
    assert_eq!(asked.len(), 1);
    let call: Value = serde_json::from_str(asked[0].1[1].as_str().unwrap()).unwrap();
    assert_eq!(call["fee_payer"], "relay", "nobody inside the proof pays: {call}");
    assert_eq!(call["relay"], json!({ "payer": PAYER, "zone_id": "zone-1" }));
    assert_eq!(call["declared"]["max_fee"], "0");
    assert!(w.lez.relay_posts.lock().unwrap().is_empty());

    // Proven: handed over with the bridge's id; then followed like any transaction.
    stand_in::answer("request_status", json!({ "request": "req-relay", "state": "done", "transaction": "abcd" }));
    let hash = "9".repeat(64);
    answer(&w, json!({ "ok": true, "tx_hash": hash }));
    let v = poll(&mut w, &job);
    assert_eq!(v["state"], "running", "{v}");
    let v = poll(&mut w, &job);
    assert_eq!(v["state"], "running", "handed over is not in a block: {v}");
    assert_eq!(*w.lez.relay_posts.lock().unwrap(), vec![json!(["abcd", false, w.b.deployment().bridge_program])]);

    w.lez.txs.lock().unwrap().push(hash.clone());
    clock.advance_s(30);
    let v = poll(&mut w, &job);
    assert_eq!(v["state"], "done", "{v}");
    assert!(v.to_string().contains(&hash) && v.to_string().contains("77"), "its transaction and block are told: {v}");
    assert_eq!(w.lez.relay_posts.lock().unwrap().len(), 1, "sent once");
    assert!(w.b.relay_proof(&w.dep_id).is_none(), "the kept proof is gone with the claim in a block");
    let _ = std::fs::remove_dir_all(&w.dir);
}

#[test]
fn a_busy_or_silent_relay_gets_the_same_proof_again_and_nothing_is_proven_twice() {
    let (mut w, clock) = world("relay-busy");
    let job = ok(&w.b.claim(w.dep_id.clone(), json!({ "relay": true }).to_string()));
    stand_in::answer("request_status", json!({ "request": "req-relay", "state": "done", "transaction": "abcd" }));
    answer(&w, json!({ "ok": false, "retry": true, "reason": "another claim is being checked" }));
    w.lez.relay_answers.lock().unwrap().push(Err(lez::http_transport_problem("https://lez.example/", "timed out reading response")));
    answer(&w, json!({ "ok": true, "tx_hash": "8".repeat(64) }));
    for _ in 0..12 {
        let v = poll(&mut w, &job);
        assert_eq!(v["state"], "running", "{v}");
        assert!(!v.to_string().contains("lez.example"), "no server words: {v}");
        clock.advance_s(60);
    }
    let posts = w.lez.relay_posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 3);
    assert!(posts.iter().all(|p| p == &posts[0]), "the same bytes each time");
    assert_eq!(stand_in::asked().iter().filter(|(m, a)| m == METHOD && a[1] != "").count(), 1);
    let _ = std::fs::remove_dir_all(&w.dir);
}

/// The answer was lost but the claim got into a block: nothing more is sent.
#[test]
fn a_claim_whose_answer_was_lost_is_found_on_the_chain() {
    let (mut w, clock) = world("relay-lost");
    let job = ok(&w.b.claim(w.dep_id.clone(), json!({ "relay": true }).to_string()));
    stand_in::answer("request_status", json!({ "request": "req-relay", "state": "done", "transaction": "abcd" }));
    w.lez.relay_answers.lock().unwrap().push(Err(lez::http_transport_problem("https://lez.example/", "timed out reading response")));
    poll(&mut w, &job);
    poll(&mut w, &job);
    *w.lez.nullifier_spent.lock().unwrap() = true;
    clock.advance_s(600);
    let v = poll(&mut w, &job);
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(w.lez.relay_posts.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&w.dir);
}

#[test]
fn a_refusal_is_told_in_the_relays_words_and_the_proof_is_used_again() {
    let (mut w, _clock) = world("relay-refused");
    let job = ok(&w.b.claim(w.dep_id.clone(), json!({ "relay": true }).to_string()));
    stand_in::answer("request_status", json!({ "request": "req-relay", "state": "done", "transaction": "abcd" }));
    answer(&w, json!({ "ok": false, "retry": false, "reason": "the relay's private claims for 24 h are used up" }));
    poll(&mut w, &job);
    let v = poll(&mut w, &job);
    assert_eq!(v["state"], "failed", "{v}");
    let text = v["error"]["message"].as_str().unwrap();
    assert!(text.contains("24 h are used up") && text.contains("Your deposit is untouched") && text.contains("same proof is used"), "{text}");
    let d = w.b.store().deposit(&w.dep_id).unwrap();
    assert_eq!(d["claimed"], false);

    // Again, after a restart: no approval, no new proof.
    let mut w = reopen(w);
    answer(&w, json!({ "ok": true, "tx_hash": "7".repeat(64) }));
    let again = ok(&w.b.claim(w.dep_id.clone(), json!({ "relay": true }).to_string()));
    assert_ne!(again["id"], job["id"]);
    poll(&mut w, &again);
    assert_eq!(w.lez.relay_posts.lock().unwrap().len(), 2);
    assert_eq!(stand_in::asked().iter().filter(|(m, a)| m == METHOD && a[1] != "").count(), 1, "one approval in all");
    let _ = std::fs::remove_dir_all(&w.dir);
}

#[test]
fn a_closed_relay_or_an_older_wallet_is_said_before_anything_is_proven() {
    let (mut w, _clock) = world("relay-closed");
    let i = info(&w, json!("its funds are low"));
    *w.lez.relay_info.lock().unwrap() = Some(i);
    let plan = ok(&w.b.claim_plan(w.dep_id.clone()));
    assert_eq!(plan["ok"], true, "the ordinary claim stays open: {plan}");
    assert_eq!(plan["relay_pays"]["available"], false);
    assert!(plan["relay_pays"]["why_not"].as_str().unwrap().contains("funds are low"), "{plan}");
    let e = err(&w.b.claim(w.dep_id.clone(), json!({ "relay": true }).to_string()));
    assert!(e.contains("funds are low") && e.contains("Nothing was proposed"), "{e}");
    assert_eq!(stand_in::asked().iter().filter(|(m, a)| m == METHOD && a[1] != "").count(), 0);

    // Today's Names Wallet: no such method. Said in plain words, the ordinary claim still works.
    let i = info(&w, Value::Null);
    *w.lez.relay_info.lock().unwrap() = Some(i);
    stand_in::refuse(METHOD, "unknown method");
    let plan = ok(&w.b.claim_plan(w.dep_id.clone()));
    assert_eq!(plan["relay_pays"]["available"], false, "{plan}");
    assert!(plan["relay_pays"]["why_not"].as_str().unwrap().contains("Names Wallet"), "{plan}");

    // A relay for another bridge, or none, is not offered at all.
    let mut other = info(&w, Value::Null);
    other["bridge"] = json!("11111111111111111111111111111111");
    *w.lez.relay_info.lock().unwrap() = Some(other);
    assert!(ok(&w.b.claim_plan(w.dep_id.clone()))["relay_pays"].is_null());
    let _ = std::fs::remove_dir_all(&w.dir);
}
