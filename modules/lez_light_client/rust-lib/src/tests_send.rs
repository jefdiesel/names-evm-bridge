// SPDX-License-Identifier: MIT OR Apache-2.0
//! The submitter (send.rs, wire.rs) on the Sepolia vectors, against an instance created from the
//! saved bootstrap: the native check with the program's own code, the transactions compared with
//! the ones the CLI builds (`lez-bridge/cli/src/attest.rs` `update_public` and `CloseJob`, rebuilt
//! here the CLI's way from the beacon API's own SSZ answers), and what each lez_core answer
//! becomes (the meanings of the CLI submitter's `read_output`).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use eth_attest::check;
use eth_attest_core::{
    Fork, Instruction as AttestInstruction, InstanceConfig, LcSummary, Message as AttestMessage, anchor_address, config_address, instance_id, job_address, store_address,
};
use lc_follower::engine::{Fail, Sent, Submitter};
use lc_follower::status::Log;
use lee_core::account::AccountId;
use serde_json::{json, Value};

use crate::beacon::{BeaconCalls, ModuleBeacon};
use crate::lez::stand_in::Lez;
use crate::lez::{LezArgs, LezChain, Mention, NATIVE};
use crate::send::{self, After, ModuleSubmitter, Step};

pub(crate) const PROGRAM: [u8; 32] = [0x7b; 32];
pub(crate) const OPERATOR: [u8; 32] = [0x0c; 32];
const SIGNERS_FINALITY: u16 = 469;

// The arguments lez_core gets, written out (not derived by the code under test): OPERATOR and
// PROGRAM in hex, and the PDAs of the test instance (store, the finality update's one anchor, the
// job of the 1447 period update, the job of id 55…55).
const OPERATOR_HEX: &str = "0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c";
const PROGRAM_HEX: &str = "7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b";
const STORE_HEX: &str = "06a43599cff8e4ee2e7ec9bc71c3abacc4f0cbe7107975123ab5bae93d919b61";
const ANCHOR_HEX: &str = "780d99aa379b074118cdd4783f1c7a9179d8674a09f34713ac60a4794b0a9fba";
const PERIOD_JOB_HEX: &str = "6d7796b32d14f7c0bf2097fb4b666718cb6677892d3b520f43be8d3619994b42";
const JOB_55_HEX: &str = "44dc313bf3f6fa2b36f84fec2777376ba133ab38bf762805ef57c7d2f2ead767";

pub(crate) fn data(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sepolia").join(name)
}
pub(crate) fn text(name: &str) -> String {
    std::fs::read_to_string(data(name)).unwrap()
}
pub(crate) fn bytes(name: &str) -> Vec<u8> {
    std::fs::read(data(name)).unwrap()
}
pub(crate) fn first_chunk(b: &[u8]) -> Vec<u8> {
    b[12..].to_vec()
}
fn hex32(s: &str) -> [u8; 32] {
    lc_follower::codec::word(s.trim()).unwrap()
}

/// Sepolia (the CLI's network table), checkpoint = the saved bootstrap's block root.
pub(crate) fn sepolia(min_participants: u16) -> InstanceConfig {
    let v = |n: u32| n.to_be_bytes();
    let forks = [(0, 0x9000_0069), (50, 0x9000_0070), (100, 0x9000_0071), (56_832, 0x9000_0072), (132_608, 0x9000_0073), (222_464, 0x9000_0074), (272_640, 0x9000_0075), (353_024, 0x9000_0076)];
    InstanceConfig {
        evm_chain_id: 11_155_111,
        genesis_validators_root: hex32("0xd8ea171f3c94aea21ebc42a1ed61052acf3f9209c00e4efbaaddac09ed9b8078"),
        genesis_time: 1_655_733_600,
        seconds_per_slot: 12,
        forks: forks.map(|(epoch, version)| Fork { epoch, version: v(version) }),
        checkpoint: hex32(&text("bootstrap.root")),
        min_participants,
        salt: [0; 32],
    }
}

/// The beacon module, answering from the saved JSON (UpdatesByRange by its start period).
#[derive(Default)]
pub(crate) struct Beacon {
    calls: Mutex<Vec<(String, Value)>>,
}
impl BeaconCalls for Beacon {
    fn init_defaults(&self) -> Result<String, String> {
        Ok(json!({"ok": true, "applied": false, "seeded": {}}).to_string())
    }
    fn config_status(&self) -> Result<String, String> {
        Ok(json!({"ok": true, "state": "configured", "chains": [{"chainId": 11_155_111, "providers": 1, "enabled": 1}]}).to_string())
    }
    fn lc_request(&self, chain_id: u64, endpoint: &str, params_json: &str, _deadline_ms: u64) -> Result<String, String> {
        assert_eq!(chain_id, 11_155_111);
        let p: Value = serde_json::from_str(params_json).unwrap();
        self.calls.lock().unwrap().push((endpoint.to_owned(), p.clone()));
        let body = match endpoint {
            "getLightClientFinalityUpdate" => text("finality_update.json"),
            "getLightClientBootstrap" => text("bootstrap.json"),
            "getLightClientUpdatesByRange" => match p["start_period"].as_u64() {
                Some(1446) => text("updates_1446.json"),
                Some(1447) => text("updates_1447.json"),
                _ => "[]".to_owned(),
            },
            _ => return Err(format!("no {endpoint}")),
        };
        Ok(json!({"ok": true, "provider": "saved", "body": body, "attempts": []}).to_string())
    }
}

struct World {
    lez: Arc<Lez>,
    config: InstanceConfig,
    store: LcSummary,
    id: [u8; 32],
    sub: ModuleSubmitter<Lez, Beacon>,
    events: Arc<Mutex<Vec<Value>>>,
    _dir: TempDir,
}

static UNIQUE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) struct TempDir(pub(crate) PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
pub(crate) fn temp(tag: &str) -> TempDir {
    let d = std::env::temp_dir().join(format!("lezlc-send-{tag}-{}-{}", std::process::id(), UNIQUE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

/// An instance created from the saved bootstrap (the program's own `bootstrap` check), held by
/// the stand-in lez_core, and the submitter over it.
fn world(tag: &str, min_participants: u16) -> World {
    let program = AccountId::new(PROGRAM);
    let config = sepolia(min_participants);
    let store = check::bootstrap(&program, &config, &bytes("bootstrap.ssz")).expect("the saved bootstrap verifies against its own root");
    let id = instance_id(&program, &config);
    // the follower's own PDA derivation agrees with the program's
    assert_eq!(lc_follower::codec::config_address(&PROGRAM, &id), *config_address(&program, &id).value());
    assert_eq!(lc_follower::codec::store_address(&PROGRAM, &id), *store_address(&program, &id).value());
    let lez = Arc::new(Lez::default());
    *lez.height.lock().unwrap() = 100;
    lez.put(*config_address(&program, &id).value(), PROGRAM, borsh::to_vec(&config).unwrap());
    lez.put(*store_address(&program, &id).value(), PROGRAM, borsh::to_vec(&store).unwrap());
    lez.put(OPERATOR, NATIVE, 1_000_000u128.to_le_bytes().to_vec());
    let dir = temp(tag);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sub = ModuleSubmitter {
        chain: LezChain { lez: lez.clone(), program: PROGRAM, instance: id },
        beacon: ModuleBeacon { calls: Beacon::default(), chain_id: 11_155_111, deadline_ms: 20_000 },
        operator: OPERATOR,
        committees: dir.0.join("committees"),
        fee_params_json: String::new(),
        dry_run: false,
        confirmations: 0,
        poll_tries: 2,
        stop: Arc::new(AtomicBool::new(false)),
        log: Log { sink: Some(events.clone()) },
        pause: |_| {},
    };
    World { lez, config, store, id, sub, events, _dir: dir }
}

fn mention(account: [u8; 32], signs: bool) -> Mention {
    Mention { account, signs, program: PROGRAM }
}

/// The CLI's `anchors_of`.
fn cli_anchors(id: &[u8; 32], prev: &LcSummary, next: &LcSummary) -> Vec<Mention> {
    let program = AccountId::new(PROGRAM);
    if next.finalized == prev.finalized {
        return Vec::new();
    }
    next.finalized.anchors().iter().map(|a| mention(*anchor_address(&program, id, a).value(), false)).collect()
}

fn committee_of_bootstrap() -> Vec<u8> {
    bytes("bootstrap.ssz")[496..496 + 24_624].to_vec()
}

#[test]
fn the_sepolia_updates_verify_natively_with_the_programs_code() {
    let w = world("verify", 342);
    assert_eq!(w.store.finalized.beacon.slot, 11_854_400);
    let p = w.sub.prepare(Step::Finality).unwrap().unwrap();
    assert_eq!(p.what, "finality");
    assert_eq!(p.signers, Some(SIGNERS_FINALITY));
    let After::Store(next) = &p.after else { panic!("{:?}", p.after) };
    assert_eq!(next.finalized.beacon.slot, 11_861_312);
    assert_eq!(p.detail["committee"], "current");
    // the committee came from the checkpoint's bootstrap and is cached by its commitment
    assert!(w.sub.committees.join(format!("{}.ssz", lc_follower::codec::hex(&w.store.current_committee))).exists());

    // the period update (the store does not know its next committee: period 1447, Begin then Finish)
    let job_dir = w._dir.0.join("job");
    let b = w.sub.prepare(Step::Begin(&job_dir)).unwrap().unwrap();
    assert_eq!(b.what, "period begin");
    assert!(matches!(b.after, After::JobOpen(_)));
    assert_eq!(std::fs::read(job_dir.join("update.ssz")).unwrap(), first_chunk(&bytes("updates_1447.ssz")));
    let f = w.sub.prepare(Step::Finish(&job_dir)).unwrap().unwrap();
    let After::Store(next) = &f.after else { panic!() };
    assert!(next.next_committee.is_some() && w.store.next_committee.is_none());
    let calls = w.sub.beacon.calls.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(e, p)| e == "getLightClientUpdatesByRange" && p["start_period"] == 1447));
}

#[test]
fn the_messages_and_mentions_are_the_clis() {
    let w = world("cli", 342);
    let program = AccountId::new(PROGRAM);
    let signer = mention(OPERATOR, true);
    let store_pda = mention(*store_address(&program, &w.id).value(), false);
    let committee = committee_of_bootstrap();

    // UpdatePublic, built as the CLI builds it from the beacon API's SSZ answer
    let update = bytes("finality_update.ssz");
    let bits = eth_attest::public::update_bits(&update, false).unwrap();
    let keys = eth_attest::public::key_witnesses(&committee, &bits).unwrap();
    let v = check::finality_public(&program, &w.config, &w.store, &committee, &keys, &update).unwrap();
    // the signature is checked: one byte of it changed, and the program refuses
    let mut forged = update.clone();
    let at = forged.len() - 8 - 40;
    forged[at] ^= 1;
    assert!(check::finality_public(&program, &w.config, &w.store, &committee, &keys, &forged).is_err());
    let cli = borsh::to_vec(&AttestMessage::Instruction(AttestInstruction::UpdatePublic { config: w.config.clone(), prev: w.store.clone(), committee: committee.clone(), keys, update })).unwrap();
    let mut cli_accounts = vec![signer.clone(), store_pda.clone()];
    cli_accounts.extend(cli_anchors(&w.id, &w.store, &v.next));
    assert!(cli_accounts.len() > 2, "the finalized header moved: its anchors are mentioned");
    let p = w.sub.prepare(Step::Finality).unwrap().unwrap();
    assert_eq!(p.tx.message, cli, "UpdatePublic: the module's bytes (from JSON) are the CLI's (from SSZ)");
    assert_eq!(p.tx.accounts, cli_accounts);
    assert_eq!((p.tx.root_mention, p.tx.payer_hex.as_str(), p.tx.fee_params_json.as_str()), (0, OPERATOR_HEX, ""), "the operator pays");

    // PeriodBegin and PeriodFinish
    let update = first_chunk(&bytes("updates_1447.ssz"));
    let bits = eth_attest::public::update_bits(&update, true).unwrap();
    let keys = eth_attest::public::key_witnesses(&committee, &bits).unwrap();
    let job = check::period_begin(&program, &w.config, &w.store, &update).unwrap();
    let jid = eth_attest_core::job_id(&job.prev, &job.update_digest);
    let job_pda = mention(*job_address(&program, &jid).value(), false);
    let dir = w._dir.0.join("job");
    let b = w.sub.prepare(Step::Begin(&dir)).unwrap().unwrap();
    let cli_begin = borsh::to_vec(&AttestMessage::Instruction(AttestInstruction::PeriodBegin { config: w.config.clone(), prev: w.store.clone(), update: update.clone() })).unwrap();
    assert_eq!(b.tx.message, cli_begin);
    assert_eq!(b.tx.accounts, vec![signer.clone(), job_pda.clone(), store_pda.clone()]);
    let mut cli_finish_accounts = vec![signer.clone(), store_pda.clone(), job_pda.clone()];
    cli_finish_accounts.extend(cli_anchors(&w.id, &job.prev, &job.next));
    let cli_finish = borsh::to_vec(&AttestMessage::Instruction(AttestInstruction::PeriodFinish { job, committee, keys })).unwrap();
    let f = w.sub.prepare(Step::Finish(&dir)).unwrap().unwrap();
    assert_eq!(f.tx.message, cli_finish);
    assert_eq!(f.tx.accounts, cli_finish_accounts);

    // CloseJob (the job PDA must hold a job)
    w.lez.put(*job_address(&program, &jid).value(), PROGRAM, vec![1, 0]);
    let c = w.sub.prepare(Step::Close(jid)).unwrap().unwrap();
    assert_eq!(c.tx.message, borsh::to_vec(&AttestMessage::Instruction(AttestInstruction::CloseJob { job_id: jid })).unwrap());
    assert_eq!(c.tx.accounts, vec![signer, job_pda, store_pda]);
}

pub(crate) const TX: &str = "5e1a1b2c3d4e5f60718293a4b5c6d7e8f90112233445566778899aabbccddeeff";

pub(crate) fn dry_ok() -> String {
    json!({"success": true, "tx_hash": "", "is_dry_run": true, "dry_run": {"fee_state": "ok", "cycles": "4100000", "fee_at_head": "321", "revert_reason": null}, "fee": null, "error": null}).to_string()
}
fn dry_revert(reason: &str) -> String {
    json!({"success": true, "tx_hash": "", "is_dry_run": true, "dry_run": {"cycles": "0", "revert_reason": reason}}).to_string()
}
pub(crate) fn sent_ok() -> String {
    json!({"success": true, "tx_hash": TX, "is_dry_run": false, "error": null}).to_string()
}

/// A real send applies: the store moves to `next` and the operator pays 500.
fn applies(w: &World, next: LcSummary) {
    let store = *store_address(&AccountId::new(PROGRAM), &w.id).value();
    *w.lez.on_include.lock().unwrap() = Some(Box::new(move |a| {
        let s = a.get_mut(&store).unwrap();
        s.states = vec![(PROGRAM, borsh::to_vec(&next).unwrap())];
        let o = a.get_mut(&OPERATOR).unwrap();
        o.states = vec![(NATIVE, 999_500u128.to_le_bytes().to_vec())];
    }));
}

/// A finality send that applies, on a chain that moves `step` blocks per height read; the
/// height reads it took.
fn send_with_confirmations(tag: &str, confirmations: u64, step: i64, stop_at_inclusion: bool) -> i64 {
    let mut w = world(tag, 342);
    let After::Store(next) = w.sub.prepare(Step::Finality).unwrap().unwrap().after else { panic!() };
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    let store = *store_address(&AccountId::new(PROGRAM), &w.id).value();
    let stop = w.sub.stop.clone();
    *w.lez.on_include.lock().unwrap() = Some(Box::new(move |a| {
        a.get_mut(&store).unwrap().states = vec![(PROGRAM, borsh::to_vec(&*next).unwrap())];
        if stop_at_inclusion {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    *w.lez.height_step.lock().unwrap() = step;
    w.sub.confirmations = confirmations;
    let before = *w.lez.height.lock().unwrap();
    let r = w.sub.finality().unwrap();
    assert!(matches!(r, Sent::Applied { .. }), "{r:?}");
    let after = *w.lez.height.lock().unwrap();
    after - before
}

#[test]
fn lez_confirmations_wait_for_that_many_blocks_after_inclusion_and_a_stop_cuts_the_wait() {
    let base = send_with_confirmations("confirm0", 0, 1, false);
    let three = send_with_confirmations("confirm3", 3, 1, false);
    // the first read, then reads until the chain is 3 blocks past it
    assert_eq!(three - base, 4, "0 confirmations: {base} reads, 3: {three}");
    // a chain that stands still (only the inclusion's block): the wait gives up after its
    // tries, then reads back
    let still = send_with_confirmations("confirmstill", 2, 0, false);
    assert_eq!(still, 1);
    // a stop during the wait (a chain that moves slowly, a wait of 1000 blocks) ends it at once
    let stopped = send_with_confirmations("confirmstop", 1000, 1, true);
    assert!(stopped - base <= 2, "{stopped} reads");
}

#[test]
fn nothing_is_sent_unless_the_opened_wallet_holds_the_operators_key() {
    let other = [0x5a; 32];
    let no_key = Fail::new(format!(
        "the opened wallet has no key for Public/{} (it holds 1 other public account): open the wallet that holds the operator account; nothing sent",
        lc_follower::codec::b58(&OPERATOR)
    ));
    for (case, list, want) in [
        // the operator only as a private account, plus another public one
        ("other", json!([{"account_id": lc_follower::codec::hex(&other), "is_public": true}, {"account_id": lc_follower::codec::hex(&OPERATOR), "is_public": false}]), no_key.what.clone()),
        ("empty", json!([]), format!("the opened wallet has no key for Public/{} (lez_core lists no public account (no wallet open, or an empty one)): open the wallet that holds the operator account; nothing sent", lc_follower::codec::b58(&OPERATOR))),
        ("garbled", json!({"accounts": 1}), "lez_core list_accounts: not a list".to_owned()),
    ] {
        let mut w = world(&format!("nokey-{case}"), 342);
        *w.lez.wallet_accounts.lock().unwrap() = Some(list);
        *w.lez.dry_answer.lock().unwrap() = dry_ok();
        *w.lez.real_answer.lock().unwrap() = sent_ok();
        assert_eq!(w.sub.finality().unwrap_err().what, want, "{case}: send");
        assert_eq!(w.sub.simulate(Step::Finality).unwrap_err().what, want, "{case}: simulate");
        assert!(w.lez.sent.lock().unwrap().is_empty(), "{case}: no send, not even a dry run");
        // the native check passed and was logged before the refusal
        let ev = w.events.lock().unwrap().clone();
        let v = ev.iter().find(|e| e["event"] == "verified").expect("a verified step");
        assert_eq!(
            (v["kind"].as_str(), v["check"].as_str(), v["finalized_slot"].as_u64(), v["signature_slot"].as_u64(), v["signers"].as_u64(), v["committee_period"].as_u64()),
            (Some("finality"), Some("eth_attest::check::finality_public"), Some(11_861_312), Some(11_861_394), Some(u64::from(SIGNERS_FINALITY)), Some(1447)),
            "{v}"
        );
    }
    // the key held (the account listed as public, the list as JSON text): the send goes on
    let w = world("key", 342);
    *w.lez.wallet_accounts.lock().unwrap() = Some(json!(json!([{"account_id": format!("0x{}", lc_follower::codec::hex(&OPERATOR)), "is_public": true}]).to_string()));
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    assert_eq!(w.sub.simulate(Step::Finality).unwrap()["outcome"], "would_apply");
    assert_eq!(w.lez.sent.lock().unwrap().len(), 1);
}

#[test]
fn a_finality_send_is_applied_after_the_dry_run_the_send_and_the_read_back() {
    let mut w = world("applied", 342);
    let After::Store(next) = w.sub.prepare(Step::Finality).unwrap().unwrap().after else { panic!() };
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    applies(&w, *next);
    assert_eq!(w.sub.finality().unwrap(), Sent::Applied { tx: Some(TX.into()), block: None, fee: Some(500) });
    let sent = w.lez.sent.lock().unwrap().clone();
    assert_eq!(sent.iter().map(|(_, d)| *d).collect::<Vec<_>>(), [true, false], "one dry run, then one send");
    assert_eq!(sent[0].0, sent[1].0, "the send is the transaction the dry run checked");
    let ev: Vec<String> = w.events.lock().unwrap().iter().map(|e| e["event"].as_str().unwrap().to_owned()).collect();
    assert_eq!(ev, ["verified", "simulated", "submitted"]);
    // the store moved: the same finality update is now "not newer", nothing sent
    match w.sub.finality().unwrap() {
        Sent::Refused { code: None, why } => assert!(why.starts_with("not newer") && why.contains("11861312"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(w.lez.sent.lock().unwrap().len(), 2);
}

#[test]
fn included_but_unchanged_is_reverted_and_unseen_is_a_failure() {
    let mut w = world("reverted", 342);
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    assert_eq!(w.sub.finality().unwrap(), Sent::Reverted { tx: Some(TX.into()), block: None });
    *w.lez.included.lock().unwrap() = false;
    let e = w.sub.finality().unwrap_err();
    assert!(e.what.contains("not seen included") && e.what.contains(TX), "{}", e.what);
}

#[test]
fn refusals_by_the_simulation_send_nothing() {
    let mut w = world("simrefused", 342);
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.dry_answer.lock().unwrap() = dry_revert("Guest panicked: RFP021-E02 signature invalid: aggregate does not verify");
    assert_eq!(w.sub.finality().unwrap(), Sent::Refused { code: Some("RFP021-E02".into()), why: "Guest panicked: RFP021-E02 signature invalid: aggregate does not verify".into() });
    *w.lez.dry_answer.lock().unwrap() = dry_revert("Execution exceeded its cycle budget of 10000000 cycles");
    match w.sub.finality().unwrap() {
        Sent::OverCap { signers, why } => assert_eq!((signers, why.contains("cycle budget")), (Some(SIGNERS_FINALITY), true)),
        other => panic!("{other:?}"),
    }
    *w.lez.dry_answer.lock().unwrap() = dry_revert("Guest panicked: index out of bounds");
    assert!(w.sub.finality().unwrap_err().what.contains("index out of bounds"));
    assert!(w.lez.sent.lock().unwrap().iter().all(|(_, dry)| *dry), "no real send");
}

#[test]
fn a_native_refusal_carries_the_programs_code_and_sends_nothing() {
    // 469 signers, a policy of 470: the program's participation refusal
    let mut w = world("native", 470);
    match w.sub.finality().unwrap() {
        Sent::Refused { code, why } => {
            assert_eq!(code.as_deref(), Some("RFP021-E11"));
            assert!(why.contains("does not verify natively, nothing sent"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(w.lez.sent.lock().unwrap().is_empty());
}

#[test]
fn a_send_lez_core_refuses_or_garbles_is_a_failure_and_dry_run_mode_sends_nothing() {
    let mut w = world("notsent", 342);
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = json!({"success": false, "tx_hash": "", "error": "send failed: wallet FFI error 5"}).to_string();
    let e = w.sub.finality().unwrap_err();
    assert!(e.what.starts_with("not sent") && e.what.contains("FFI error 5"), "{}", e.what);
    *w.lez.real_answer.lock().unwrap() = "garbage".into();
    assert!(w.sub.finality().unwrap_err().what.contains("whether it went in is unknown"));
    // the stop flag before the real send
    w.sub.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let n = w.lez.sent.lock().unwrap().len();
    assert!(w.sub.finality().unwrap_err().what.contains("stopping"));
    assert_eq!(w.lez.sent.lock().unwrap().len(), n + 1, "only the dry run");
    w.sub.stop.store(false, std::sync::atomic::Ordering::SeqCst);
    w.sub.dry_run = true;
    match w.sub.finality().unwrap() {
        Sent::Refused { code: None, why } => assert!(why.starts_with("dry run"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(w.lez.sent.lock().unwrap()[n..].iter().all(|(_, dry)| *dry));
    let s = w.sub.simulate(Step::Finality).unwrap();
    assert_eq!((s["outcome"].as_str(), s["cycles"].as_u64(), s["fee_at_head"].as_str()), (Some("would_apply"), Some(4_100_000), Some("321")));
}

#[test]
fn a_period_update_begins_and_finishes() {
    let mut w = world("period", 342);
    let dir = w._dir.0.join("job");
    let b = w.sub.prepare(Step::Begin(&dir)).unwrap().unwrap();
    let After::JobOpen(job_pda) = b.after else { panic!() };
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    let store_bytes = borsh::to_vec(&w.store).unwrap();
    *w.lez.on_include.lock().unwrap() = Some(Box::new(move |a| {
        let mut open = vec![0u8];
        open.extend(&store_bytes);
        a.insert(job_pda, crate::lez::Account { nonce: 0, states: vec![(PROGRAM, open)] });
    }));
    assert!(matches!(w.sub.period_begin(&dir).unwrap(), Sent::Applied { .. }));
    let After::Store(next) = w.sub.prepare(Step::Finish(&dir)).unwrap().unwrap().after else { panic!() };
    applies(&w, *next);
    assert!(matches!(w.sub.period_finish(&dir).unwrap(), Sent::Applied { fee: Some(500), .. }));
}

#[test]
fn closing_a_job_the_chain_does_not_hold_sends_nothing() {
    let mut w = world("close", 342);
    let jid = [0x44; 32];
    match w.sub.close_job(&jid).unwrap() {
        Sent::Refused { code: None, why } => assert!(why.starts_with("no job 0x4444") && why.ends_with("nothing sent"), "{why}"),
        other => panic!("{other:?}"),
    }
    let pda = *job_address(&AccountId::new(PROGRAM), &jid).value();
    w.lez.put(pda, PROGRAM, vec![1, 9, 9]);
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    *w.lez.on_include.lock().unwrap() = Some(Box::new(move |a| {
        a.get_mut(&pda).unwrap().states = vec![(PROGRAM, Vec::new())];
    }));
    assert!(matches!(w.sub.close_job(&jid).unwrap(), Sent::Applied { .. }));
}

#[test]
fn no_wallet_open_is_a_failure_never_an_absent_instance() {
    let mut w = world("nowallet", 342);
    *w.lez.no_wallet.lock().unwrap() = true;
    assert!(w.sub.finality().is_err());
    assert!(w.sub.close_job(&[1; 32]).is_err(), "an empty answer is not \"no job\" without the positive control");
    assert!(w.lez.sent.lock().unwrap().is_empty());
}

#[test]
fn the_dry_run_and_send_answers_read_as_read_output_reads_the_clis() {
    use send::{read_dry_run, read_send};
    assert!(read_dry_run(&dry_ok(), None).unwrap().is_ok());
    // the host encoded the text once more
    assert!(read_dry_run(&serde_json::to_string(&dry_ok()).unwrap(), None).unwrap().is_ok());
    assert!(read_dry_run("", None).unwrap_err().what.contains("no wallet"));
    assert!(read_dry_run("{", None).is_err());
    assert!(read_dry_run(&json!({"success": false, "error": "no wallet open"}).to_string(), None).unwrap_err().what.contains("no wallet open"));
    assert!(read_dry_run(&json!({"success": true, "is_dry_run": false}).to_string(), None).is_err());
    assert!(read_dry_run(&json!({"success": true, "tx_hash": TX, "is_dry_run": true}).to_string(), None).unwrap_err().what.contains("when a dry run was asked"));
    assert_eq!(read_dry_run(&dry_revert("x RFP021-E10 not newer"), None).unwrap().unwrap_err(), Sent::Refused { code: Some("RFP021-E10".into()), why: "x RFP021-E10 not newer".into() });
    assert!(matches!(read_dry_run(&dry_revert("Execution exceeded its cycle budget of 10000000 cycles"), Some(300)).unwrap().unwrap_err(), Sent::OverCap { signers: Some(300), .. }));
    // a key in a URL inside a reason is not repeated
    let e = read_dry_run(&dry_revert("fetch https://x.example/v1/SECRETKEY failed"), None).unwrap_err();
    assert!(!e.what.contains("SECRETKEY"), "{}", e.what);
    // lez_core's bare "wallet FFI error N": which call, and where the reason is
    let e = read_dry_run(&json!({"success": false, "error": "send_generic_public_transaction: wallet FFI error 99"}).to_string(), None).unwrap_err();
    assert_eq!(e.what, "lez_core send_generic_public_transaction (dry run) failed: send_generic_public_transaction: wallet FFI error 99; lez_core's own log line (in the daemon's log) has the reason");
    let e = read_send(&json!({"success": false, "tx_hash": "", "error": "wallet FFI error 5"}).to_string()).unwrap_err();
    assert!(e.what.starts_with("not sent: lez_core send_generic_public_transaction failed: wallet FFI error 5; lez_core's own log line"), "{}", e.what);
    assert_eq!(read_dry_run(&json!({"success": false}).to_string(), None).unwrap_err().what, "lez_core send_generic_public_transaction (dry run) failed: no error text");
    assert_eq!(read_send(&sent_ok()).unwrap(), TX);
    assert!(read_send(&json!({"success": true, "tx_hash": ""}).to_string()).is_err());
    assert!(read_send("").unwrap_err().what.contains("unknown"));
}

/// lez_core's arguments for a transaction over `ids`: root 0, the operator paying, every mention
/// of the attestation program's actor state, no fee parameters.
fn lez_args(ids: &[&str], signing: &[bool], message: Vec<u8>, dry_run: bool) -> LezArgs {
    LezArgs {
        account_ids: ids.iter().map(|s| (*s).to_owned()).collect(),
        root_mention: 0,
        signing_requirements: signing.to_vec(),
        message,
        payer_account_id_hex: OPERATOR_HEX.to_owned(),
        actor_state_program_account_ids_hex: vec![PROGRAM_HEX.to_owned(); ids.len()],
        fee_params_json: String::new(),
        dry_run,
    }
}

#[test]
fn lez_core_gets_these_exact_arguments_with_the_operator_paying() {
    // UpdatePublic as it reached lez_core: the dry run, then the send, with the same arguments
    let mut w = world("args", 342);
    let After::Store(next) = w.sub.prepare(Step::Finality).unwrap().unwrap().after else { panic!() };
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    applies(&w, *next);
    assert!(matches!(w.sub.finality().unwrap(), Sent::Applied { .. }));
    let got = w.lez.args.lock().unwrap().clone();
    assert_eq!(got.len(), 2);
    let m = got[0].message.clone();
    assert_eq!((m.len(), &m[..2]), (30_873, &[0u8, 2][..]), "Message::Instruction(UpdatePublic {{ … }})");
    assert_eq!(got[0], lez_args(&[OPERATOR_HEX, STORE_HEX, ANCHOR_HEX], &[true, false, false], m.clone(), true));
    assert_eq!(got[1], lez_args(&[OPERATOR_HEX, STORE_HEX, ANCHOR_HEX], &[true, false, false], m, false));

    // PeriodBegin, PeriodFinish and CloseJob
    let w = world("args2", 342);
    let dir = w._dir.0.join("job");
    let b = w.sub.prepare(Step::Begin(&dir)).unwrap().unwrap().tx.lez_args(true);
    assert_eq!((b.message.len(), &b.message[..2]), (26_907, &[0u8, 3][..]), "PeriodBegin");
    assert_eq!(b, lez_args(&[OPERATOR_HEX, PERIOD_JOB_HEX, STORE_HEX], &[true, false, false], b.message.clone(), true));
    let f = w.sub.prepare(Step::Finish(&dir)).unwrap().unwrap().tx.lez_args(true);
    assert_eq!((f.message.len(), &f.message[..2]), (28_885, &[0u8, 4][..]), "PeriodFinish");
    assert_eq!(f, lez_args(&[OPERATOR_HEX, STORE_HEX, PERIOD_JOB_HEX], &[true, false, false], f.message.clone(), true));
    let jid = [0x55; 32];
    w.lez.put(*job_address(&AccountId::new(PROGRAM), &jid).value(), PROGRAM, vec![1, 0]);
    let c = w.sub.prepare(Step::Close(jid)).unwrap().unwrap().tx.lez_args(true);
    let mut close = vec![0u8, 5];
    close.extend([0x55; 32]);
    assert_eq!(c, lez_args(&[OPERATOR_HEX, JOB_55_HEX, STORE_HEX], &[true, false, false], close, true));

    // the same call by hand: one shell word per argument, every hex a string
    let want = format!(
        "logosctl call lez_core send_generic_public_transaction 'json:[\"{OPERATOR_HEX}\",\"{JOB_55_HEX}\",\"{STORE_HEX}\"]' '0' \
         'json:[true,false,false]' 'json:{{\"_bytes\":\"AAVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVVQ\"}}' 'str:{OPERATOR_HEX}' \
         'json:[\"{PROGRAM_HEX}\",\"{PROGRAM_HEX}\",\"{PROGRAM_HEX}\"]' 'str:' 'true'"
    );
    assert_eq!(c.logosctl(), want);
}

#[test]
fn a_failed_dry_run_leaves_the_call_to_run_by_hand() {
    let mut w = world("replay", 342);
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.dry_answer.lock().unwrap() = json!({"success": false, "tx_hash": "", "error": "send_generic_public_transaction: wallet FFI error 99"}).to_string();
    let e = w.sub.finality().unwrap_err();
    let file = w._dir.0.join(send::LAST_DRY_RUN);
    assert!(e.what.contains("FFI error 99") && e.what.ends_with(&format!("the call, to run by hand: sh {}", file.display())), "{}", e.what);
    let called = w.lez.args.lock().unwrap()[0].clone();
    let line = called.logosctl();
    let text = std::fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().nth(2), Some(line.as_str()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // the line carries the message lez_core got, and the operator as payer
    let b64 = line.split("{\"_bytes\":\"").nth(1).unwrap().split('"').next().unwrap();
    assert_eq!(logos_rust_sdk::bytes::decode(&json!({ "_bytes": b64 })).unwrap(), called.message);
    assert!(line.contains(&format!("'str:{OPERATOR_HEX}'")), "{line}");
    assert!(w.lez.sent.lock().unwrap().iter().all(|(_, dry)| *dry), "nothing sent");
}

#[test]
fn a_program_that_finds_no_signer_names_the_lez_core_fix_and_sends_nothing() {
    let mut w = world("unsigned", 342);
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.dry_answer.lock().unwrap() = dry_revert("Guest panicked: RFP021-E12 not permitted: the submitter's account must sign");
    let e = w.sub.finality().unwrap_err();
    assert!(e.what.contains("the submitter's account must sign") && e.what.contains(send::SIGNER_DROPPED) && e.what.contains("PR #90"), "{}", e.what);
    assert!(w.lez.sent.lock().unwrap().iter().all(|(_, dry)| *dry), "no real send");
}

/// A CloseJob dry run to run by hand against a real instance: `LC_PROGRAM` (base58),
/// `LC_INSTANCE` (0x + 64 hex) and `LC_OPERATOR` (`Public/<base58>` or 64 hex), as for
/// `scripts/headless-dry-run.sh`; job id `LC_JOB_ID` (64 hex, default 11…11, a job no one opened).
/// `LC_PROGRAM=… LC_INSTANCE=… LC_OPERATOR=… cg.sh NAME DIR test print_a_close_job_probe -- --ignored --nocapture`
#[test]
#[ignore = "prints a logosctl line for a real instance: needs LC_PROGRAM, LC_INSTANCE, LC_OPERATOR"]
fn print_a_close_job_probe() {
    use lc_follower::codec;
    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let id = |s: &str| {
        let t = s.trim().trim_start_matches("0x");
        if t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()) { codec::word(t) } else { codec::account_id(s) }
    };
    let program = AccountId::new(codec::account_id(&env("LC_PROGRAM")).unwrap());
    let instance = codec::word(env("LC_INSTANCE").trim_start_matches("0x")).unwrap();
    let operator = AccountId::new(id(&env("LC_OPERATOR")).unwrap());
    let job_id = std::env::var("LC_JOB_ID").map(|j| codec::word(j.trim_start_matches("0x")).unwrap()).unwrap_or([0x11; 32]);
    let tx = crate::wire::close_job(&program, &instance, &operator, job_id).unwrap();
    println!("{}", tx.lez_args(true).logosctl());
}
