//! The posting rule where the port decides otherwise than `relayer.py` (the agreement replay stops at those steps),
//! the intent before the post, and the pure helpers ported from the Python's own tests.

use super::agreement::{CountKeys, FakeChain, FakeCli, MemLog, MemStore};
use super::core::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;

const DAY: u64 = 1_800_000_000;
const PAYER: &str = "RLYpayer1111111111111111111111111111111111";

fn body(check_only: bool) -> String {
    json!({"tx": "ab".repeat(100), "check_only": check_only}).to_string()
}

struct World<'a> {
    set: Settings,
    chain: &'a FakeChain,
    cli: FakeCli<'a>,
    store: MemStore,
    log: MemLog,
    keys: CountKeys,
    relay: Relay,
}

impl<'a> World<'a> {
    fn new(chain: &'a FakeChain) -> Self {
        let mut set = Settings::new(PAYER, "BRIDGE");
        set.reconcile_every_s = 0;
        set.drop_confirm_blocks = 0;
        set.max_relays = 2;
        Self {
            set,
            chain,
            cli: FakeCli::new(chain, PAYER),
            store: MemStore::default(),
            log: MemLog::default(),
            keys: CountKeys::default(),
            relay: Relay::new(State::default()),
        }
    }

    fn go(&mut self, now: u64, check_only: bool) -> Value {
        self.chain.now.set(now);
        let desk = BTreeSet::new;
        let cx = Ctx {
            set: &self.set,
            cli: &self.cli,
            chain: self.chain,
            store: &self.store,
            log: &self.log,
            keys: &self.keys,
            desk: &desk,
        };
        self.relay.handle(&cx, &body(check_only), "1.2.3.4", now)
    }

    fn pass(&mut self, now: u64) {
        self.chain.now.set(now);
        let desk = BTreeSet::new;
        let cx = Ctx {
            set: &self.set,
            cli: &self.cli,
            chain: self.chain,
            store: &self.store,
            log: &self.log,
            keys: &self.keys,
            desk: &desk,
        };
        self.relay.reconcile(&cx, now, true);
    }

    fn rec(&self) -> Record {
        self.relay.state.nullifiers[&*self.cli.nf.borrow()].clone()
    }

    fn lost_answer(&self, hash: Option<String>) {
        *self.cli.submit.borrow_mut() = json!({"ok": false, "reason": "relay error: timed out", "retry": true, "cli_failed": true, "tx_hash": hash});
    }
}

/// 15 s blocks from DAY at height 100 (the fake chain).
fn at_block(n: u64) -> u64 {
    DAY + 15 * n
}

#[test]
fn the_intent_is_on_disk_before_the_payer_signs_and_a_failed_save_posts_nothing() {
    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    assert_eq!(w.go(DAY, false)["ok"], json!(true));
    let saved = w.store.saved.borrow();
    let nf = w.cli.nf.borrow().clone();
    assert_eq!(saved[saved.len() - 2].nullifiers[&nf].status, Status::Pending, "the mark before the submit");
    assert_eq!(w.rec().status, Status::Sent);
    drop(saved);

    struct Broken;
    impl Store for Broken {
        fn save(&self, s: &State) -> Result<(), String> {
            if s.inflight.is_some() { Err("disk full".into()) } else { Ok(()) }
        }
    }
    let chain2 = FakeChain::new(DAY, 15);
    let w2 = World::new(&chain2);
    let mut relay = Relay::new(State::default());
    let desk = BTreeSet::new;
    let cx = Ctx { set: &w2.set, cli: &w2.cli, chain: &chain2, store: &Broken, log: &w2.log, keys: &w2.keys, desk: &desk };
    let out = relay.handle(&cx, &body(false), "1.2.3.4", DAY);
    assert_eq!(out, json!({"ok": false, "reason": super::text::GENERIC_ERROR, "retry": true}));
    assert_eq!(*w2.cli.calls.borrow(), vec![false], "checked, never submitted");
    assert!(relay.state.nullifiers.is_empty() && relay.state.inflight.is_none() && relay.state.window.relayed.is_empty());
}

#[test]
fn a_lost_answer_goes_stale_after_the_bounded_wait_and_the_same_claim_may_be_posted_again() {
    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    let first = w.cli.hash();
    w.lost_answer(Some(first.clone()));
    assert_eq!(w.go(DAY, false)["ok"], json!(false));
    assert_eq!(w.rec().status, Status::Uncertain);
    assert_eq!(w.rec().posted_at_height, Some(100));
    *w.cli.submit.borrow_mut() = Value::Null;
    // 11 blocks: still in flight (busy), nothing posted
    assert!(w.go(at_block(11), false)["reason"].as_str().unwrap().contains("stale nonce: busy"));
    // 12 blocks, not in a block, no nonce moved, the nullifier unspent: stale, no longer in flight
    w.pass(at_block(12));
    assert_eq!((w.rec().status, w.relay.state.inflight.clone()), (Status::Stale, None));
    let calls_before = w.cli.calls.borrow().len();
    let out = w.go(at_block(13), false);
    assert_eq!(out, json!({"ok": true, "tx_hash": w.cli.hash()}), "posted again");
    let g = w.rec();
    assert_eq!((g.status, g.reposts, g.relays, g.stale_txs.clone()), (Status::Sent, 1, 2, vec![first.clone()]));
    assert_eq!(*w.cli.calls.borrow(), [vec![false, true], vec![false; calls_before - 2], vec![false, true]].concat());
    assert_eq!(w.relay.state.window.relayed.len(), 2, "the stale post keeps its slot (it may be charged)");
}

#[test]
fn a_stale_post_that_lands_later_settles_the_record_and_reposts_are_capped() {
    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    w.set.max_reposts = 1;
    // two posts whose answers were lost, under different hashes
    w.lost_answer(Some("aa".repeat(32)));
    w.go(DAY, false);
    w.pass(at_block(12));
    w.lost_answer(Some("bb".repeat(32)));
    w.go(at_block(13), false);
    assert_eq!(w.rec().stale_txs, vec!["aa".repeat(32)]);
    w.pass(at_block(25));
    assert_eq!(w.rec().status, Status::Stale);
    // a third post is refused: the claim was posted again max_reposts times
    *w.cli.submit.borrow_mut() = Value::Null;
    let out = w.go(at_block(26), false);
    assert!(out["reason"].as_str().unwrap().contains("still not in a block after 1 more posts"), "{out}");
    // the FIRST post lands late: the record is settled from its hash
    chain.land(PAYER, &"aa".repeat(32), 130);
    w.pass(at_block(27));
    let g = w.rec();
    assert_eq!((g.status, g.tx_hash.clone(), g.block, g.stale_txs.len()), (Status::Submitted, Some("aa".repeat(32)), Some(130), 0));
}

#[test]
fn a_spent_nullifier_settles_the_claim_and_an_unreadable_one_changes_nothing() {
    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    w.lost_answer(None);
    w.go(DAY, false);
    let nf = w.cli.nf.borrow().clone();
    // the reads fail: nothing moves, the payer stays busy
    chain.fail.set(true);
    w.pass(at_block(30));
    assert_eq!((w.rec().status, w.relay.state.inflight.clone()), (Status::Uncertain, Some(nf.clone())));
    chain.fail.set(false);
    // the nullifier reads spent with no hash of ours in a block: it landed
    chain.spent.borrow_mut().insert(nf.clone());
    w.pass(at_block(31));
    let g = w.rec();
    assert_eq!((g.status, w.relay.state.inflight.clone()), (Status::Submitted, None));
    assert!(g.reason.unwrap().contains("nullifier is spent"));
}

#[test]
fn no_hash_and_both_nonces_moved_counts_a_claim_as_relayed_and_leaves_a_burn_uncertain() {
    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    w.lost_answer(None);
    w.go(DAY, false);
    chain.land(PAYER, "unrelated", 101);
    w.pass(at_block(2));
    assert_eq!(w.rec().status, Status::Submitted);
    // max_relays 2 and retry_after 90 s: one retry later, as an included claim that did not apply
    assert!(w.go(at_block(3), false)["reason"].as_str().unwrap().contains("already relayed"));
    *w.cli.submit.borrow_mut() = Value::Null;
    assert_eq!(w.go(at_block(10), false)["ok"], json!(true));

    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    *w.cli.bsubmit.borrow_mut() = json!({"ok": false, "reason": "relay error: timed out", "retry": true, "cli_failed": true});
    let desk = BTreeSet::new;
    let cx = Ctx { set: &w.set, cli: &w.cli, chain: &chain, store: &w.store, log: &w.log, keys: &w.keys, desk: &desk };
    w.relay.handle_burn(&cx, &body(false), "1.2.3.4", DAY);
    chain.land(PAYER, "unrelated", 101);
    chain.now.set(at_block(2));
    w.relay.reconcile(&cx, at_block(2), true);
    let key = format!("exit:{}", w.cli.exit.borrow());
    let g = &w.relay.state.nullifiers[&key];
    assert_eq!((g.status, g.payer_nonce), (Status::Uncertain, None), "never relayed again; the sender makes a new exit");
}

#[test]
fn a_height_unread_at_the_post_is_filled_by_the_next_pass_and_the_wait_counts_from_there() {
    let chain = FakeChain::new(DAY, 15);
    let mut w = World::new(&chain);
    w.lost_answer(Some(w.cli.hash()));
    w.go(DAY, false);
    let nf = w.cli.nf.borrow().clone();
    w.relay.state.nullifiers.get_mut(&nf).unwrap().posted_at_height = None;
    w.pass(at_block(20));
    assert_eq!((w.rec().status, w.rec().posted_at_height), (Status::Uncertain, Some(120)));
    w.pass(at_block(31));
    assert_eq!(w.rec().status, Status::Uncertain);
    w.pass(at_block(32));
    assert_eq!(w.rec().status, Status::Stale);
}

#[test]
fn pending_at_start_is_uncertain_and_settled_by_the_rule() {
    let mut s = State::default();
    let chain = FakeChain::new(DAY, 15);
    let w = World::new(&chain);
    let rec: Record = serde_json::from_value(json!({"status": "pending", "at": DAY, "claimer": "Claimer1", "max_fee": "1",
        "relays": 1, "txs": [], "drops": 0, "payer_nonce": 0, "claimer_nonce": 0})).unwrap();
    s.nullifiers.insert("0xnf".into(), rec);
    s.inflight = Some("0xnf".into());
    let mut relay = Relay::new(s);
    assert!(relay.recover(&w.log));
    assert_eq!(relay.state.nullifiers["0xnf"].status, Status::Uncertain);
    assert!(!relay.recover(&w.log));
}

#[test]
fn the_genesis_hash_is_read_from_the_header_not_the_whole_block() {
    use super::crypto::hex;
    let b64 = |b: &[u8]| {
        // standard base64, padded
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in b.chunks(3) {
            let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..4 {
                if i <= c.len() {
                    out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    };
    let mut hdr = 1u64.to_le_bytes().to_vec();
    hdr.extend([0u8; 32]);
    hdr.extend([0x5a; 32]);
    hdr.extend(0u64.to_le_bytes());
    let body = [0u8; 8];
    for status in [0u8, 2] {
        let block = [hdr.clone(), body.to_vec(), vec![status]].concat();
        assert_eq!(genesis_hash(&json!(b64(&block))), Some(hex(&[0x5a; 32])));
    }
    let mut two = 2u64.to_le_bytes().to_vec();
    two.extend([0u8; 72]);
    assert_eq!(genesis_hash(&json!(b64(&two))), None, "not block 1");
    assert_eq!(genesis_hash(&json!("not base64!")), None);
    assert_eq!(genesis_hash(&json!({"header": {"hash": "ab"}})), Some("ab".into()));
}

#[test]
fn the_payer_is_bound_to_one_chain() {
    let p = "/x/relay-chain.json";
    assert!(binding_problem(None, PAYER, "chan-A", Some("genesis-A"), p).unwrap().contains("no chain binding"));
    let b = Binding { payer: PAYER.into(), channel_id: "chan-A".into(), genesis: Some("genesis-A".into()), bound_at: None };
    assert_eq!(binding_problem(Some(&b), PAYER, "chan-A", Some("genesis-A"), p), None);
    assert_eq!(binding_problem(Some(&b), PAYER, "chan-A", None, p), None, "the genesis when both sides read it");
    assert!(binding_problem(Some(&b), PAYER, "chan-B", Some("genesis-B"), p).unwrap().contains("bound to another chain"));
    assert!(binding_problem(Some(&b), PAYER, "chan-A", Some("genesis-A2"), p).unwrap().contains("bound to another chain"));
    assert!(binding_problem(Some(&b), "OTHER", "chan-A", Some("genesis-A"), p).unwrap().contains("names payer"));
}

#[test]
fn desk_commitments_reads_the_daemon_state_and_skips_refused_events() {
    let d = std::env::temp_dir().join(format!("lez_op_desk_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("grants.json");
    std::fs::write(&p, r#"{"events": {"0xAA": {}, "0xbb": {"refused": "x"}}}"#).unwrap();
    assert_eq!(desk_commitments(&p), BTreeSet::from(["0xaa".to_owned()]));
    assert!(desk_commitments(&d.join("missing.json")).is_empty());
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn client_keys_and_the_day() {
    assert_eq!(client_key("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
    assert_eq!(client_key("::ffff:198.51.100.7"), "198.51.100.7");
    assert_eq!(client_key("198.51.100.7"), "198.51.100.7");
    assert_eq!(day(DAY), "2027-01-15");
}

#[test]
fn a_light_client_relay_takes_larger_claims_and_can_refuse_burns() {
    let mut set = Settings::new(PAYER, "BRIDGE");
    assert_eq!((set.max_tx_bytes, set.max_body(), set.burns), (8192, 20000, true));
    set.max_tx_bytes = 12288;
    set.burns = false;
    assert_eq!(set.max_body(), 28576);
    let chain = FakeChain::new(DAY, 15);
    let w = World::new(&chain);
    let desk = BTreeSet::new;
    let cx = Ctx { set: &set, cli: &w.cli, chain: &chain, store: &w.store, log: &w.log, keys: &w.keys, desk: &desk };
    let mut relay = Relay::new(State::default());
    let out = relay.handle_burn(&cx, &body(false), "198.51.100.9", DAY);
    assert_eq!(out, json!({"ok": false, "reason": "this relay pays for claims only, not burns", "retry": false}));
    let big = json!({"tx": "ab".repeat(12288)}).to_string();
    assert_eq!(relay.handle(&cx, &big, "198.51.100.9", DAY)["ok"], json!(true));
}
