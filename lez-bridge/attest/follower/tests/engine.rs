// SPDX-License-Identifier: MIT OR Apache-2.0
//! The follower against a stand-in chain that applies updates the way the attestation program
//! does (finality moves the slot; a period update learns the next committee, or rotates into the
//! next period when it is known; a job PDA per (store, update)). Covers RFP-021 R4, R5, R7, R9, R10
//! and the stops, and the public-only rules of `public-demo/prove/lc-handoff.sh` (its four tests of
//! 2026-12-21 in `test_lc_handoff.py`, one for one, and the cases around them).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use lc_follower::codec::{self, SLOTS_PER_PERIOD};
use lc_follower::engine::{Beacon, Chain, Clock, Fail, Follower, Ids, Next, Sent, Submitter};
use lc_follower::plan::{Finality, Policy};
use lc_follower::status::{Log, Status};
use serde_json::Value;

const PROGRAM: [u8; 32] = [7; 32];
const INSTANCE: [u8; 32] = [8; 32];
const GENESIS: u64 = 1_655_733_600;
const P: u64 = 1416;

#[derive(Clone)]
struct St {
    slot: u64,
    next: Option<u64>, // committee number known as next
    current: u64,
    updates: u64,
}

fn store_bytes(s: &St) -> Vec<u8> {
    let mut b = INSTANCE.to_vec();
    b.extend(11_155_111u64.to_le_bytes());
    b.extend(s.slot.to_le_bytes());
    b.extend(0u64.to_le_bytes());
    b.extend([0u8; 96 + 32]);
    b.extend([s.slot as u8; 32]); // block hash
    b.extend([0, 0]); // no state root, no block number (Gloas)
    b.extend([s.current as u8; 32]);
    match s.next {
        Some(n) => {
            b.push(1);
            b.extend([n as u8; 32]);
        }
        None => b.push(0),
    }
    b.extend(s.updates.to_le_bytes());
    b
}

fn config_bytes() -> Vec<u8> {
    let mut b = 11_155_111u64.to_le_bytes().to_vec();
    b.extend([0u8; 32]);
    b.extend(GENESIS.to_le_bytes());
    b.extend(12u64.to_le_bytes());
    for _ in 0..8 {
        b.extend([0u8; 12]);
    }
    b.extend([0u8; 32]);
    b.extend(342u16.to_le_bytes());
    b.extend([0u8; 32]);
    b
}

fn slot_ms(slot: u64) -> u64 {
    (GENESIS + slot * 12) * 1000
}

struct World {
    store: St,
    eth: Finality,
    jobs: std::collections::HashMap<[u8; 32], Vec<u8>>,
    calls: Vec<String>,
    fail_reads: u32,
    revert_next: bool,
    /// The period update a beacon node serves for each period (its bytes).
    served: std::collections::HashMap<u64, Vec<u8>>,
    /// Two Begins in flight at once: the simulation of the second passed before the first landed,
    /// so the second is included and reverts (the program: "RFP021-E09 … this job exists").
    begin_race: bool,
    /// Signers of Ethereum's best update per period (the beacon's `/light_client/updates`).
    signers: std::collections::HashMap<u64, u16>,
    /// A period Finish over the cycle cap below this many signers (0: never).
    cap_below: u16,
    /// A finality update over the cycle cap (its signers).
    finality_over_cap: Option<u16>,
    /// The next this many close-job runs fail.
    close_fail: u32,
    /// The next this many period Finishes are refused (a code other than E09/E10).
    finish_refuse: u32,
    /// The next this many signer reads fail (a 429).
    signers_fail: u32,
}

type W = Rc<RefCell<World>>;

struct FakeChain(W);
impl Chain for FakeChain {
    fn state(&self, account: &[u8; 32], program: &[u8; 32]) -> Result<Option<Vec<u8>>, Fail> {
        let mut w = self.0.borrow_mut();
        if w.fail_reads > 0 {
            w.fail_reads -= 1;
            return Err(Fail { what: "HTTP 429".into(), retry_after_s: Some(45) });
        }
        assert_eq!(program, &PROGRAM);
        if *account == codec::store_address(&PROGRAM, &INSTANCE) {
            return Ok(Some(store_bytes(&w.store)));
        }
        if *account == codec::config_address(&PROGRAM, &INSTANCE) {
            return Ok(Some(config_bytes()));
        }
        Ok(w.jobs.get(account).cloned())
    }
    fn balance(&self, _: &[u8; 32]) -> Result<u128, Fail> {
        Ok(10_000_000_000)
    }
}

struct FakeBeacon(W);
impl Beacon for FakeBeacon {
    fn finality(&self) -> Result<Finality, Fail> {
        Ok(self.0.borrow().eth)
    }
    fn describe(&self) -> String {
        "fake".into()
    }
    fn best_update_signers(&self, period: u64) -> Result<Option<u16>, Fail> {
        let mut w = self.0.borrow_mut();
        w.calls.push(format!("signers {period}"));
        if w.signers_fail > 0 {
            w.signers_fail -= 1;
            return Err(Fail { what: "HTTP 429".into(), retry_after_s: None });
        }
        Ok(w.signers.get(&period).copied())
    }
}

/// The CLI's calls, without the beacon's signer reads.
fn sends(w: &W) -> Vec<String> {
    w.borrow().calls.iter().filter(|c| !c.starts_with("signers")).cloned().collect()
}

/// The program's period update rules, applied to the stand-in store.
fn apply_period(w: &mut World) {
    let p = w.store.slot / SLOTS_PER_PERIOD;
    match w.store.next {
        None => w.store.next = Some(p + 1),
        Some(n) => {
            w.store = St { slot: (p + 1) * SLOTS_PER_PERIOD + 100, current: n, next: Some(n + 1), updates: w.store.updates };
        }
    }
    w.store.updates += 1;
}

/// Which period's update the CLI fetches for the store (attest.rs `fetch_update`).
fn cli_period(w: &World) -> u64 {
    let p = w.store.slot / SLOTS_PER_PERIOD;
    if w.store.next.is_some() { p + 1 } else { p }
}

struct FakeCli(W);
impl FakeCli {
    fn job_addr(w: &World, update: &[u8]) -> [u8; 32] {
        codec::job_address(&PROGRAM, &codec::job_id(&store_bytes(&w.store), &codec::sha256(&[update])))
    }
}
impl Submitter for FakeCli {
    fn finality(&mut self) -> Result<Sent, Fail> {
        let mut w = self.0.borrow_mut();
        w.calls.push("finality".into());
        if w.eth.finalized_slot <= w.store.slot {
            return Ok(Sent::Refused { code: Some("RFP021-E10".into()), why: "RFP021-E10 not newer".into() });
        }
        if std::mem::take(&mut w.revert_next) {
            return Ok(Sent::Reverted { tx: None, block: Some(1) });
        }
        if let Some(n) = w.finality_over_cap {
            return Ok(Sent::OverCap { signers: Some(n), why: "Error: Execution exceeded its cycle budget of 10000000 cycles".into() });
        }
        w.store.slot = w.eth.finalized_slot;
        w.store.updates += 1;
        Ok(Sent::Applied { tx: Some("ab".repeat(32)), block: Some(10), fee: Some(9_000_000) })
    }
    fn period_begin(&mut self, dir: &Path) -> Result<Sent, Fail> {
        let mut w = self.0.borrow_mut();
        w.calls.push("begin".into());
        let period = cli_period(&w);
        let update = w.served.get(&period).cloned().unwrap_or_else(|| format!("update-{period}").into_bytes());
        std::fs::write(dir.join("update.ssz"), &update).unwrap(); // --save-dir writes before sending
        let addr = Self::job_addr(&w, &update);
        if w.jobs.contains_key(&addr) {
            if w.begin_race {
                return Ok(Sent::Reverted { tx: Some("cd".repeat(32)), block: Some(13) });
            }
            return Ok(Sent::Refused { code: Some("RFP021-E09".into()), why: "RFP021-E09 stale or replayed: job exists".into() });
        }
        let mut st = vec![0u8];
        st.extend(store_bytes(&w.store));
        st.extend([0xEE; 40]);
        w.jobs.insert(addr, st);
        Ok(Sent::Applied { tx: None, block: Some(11), fee: Some(3_200_000) })
    }
    fn period_finish(&mut self, dir: &Path) -> Result<Sent, Fail> {
        let mut w = self.0.borrow_mut();
        w.calls.push("finish".into());
        let update = std::fs::read(dir.join("update.ssz")).unwrap();
        let addr = Self::job_addr(&w, &update);
        match w.jobs.get(&addr) {
            Some(s) if s[0] == 0 => {}
            _ => return Ok(Sent::Refused { code: Some("RFP021-E13".into()), why: "no open job".into() }),
        }
        if w.finish_refuse > 0 {
            w.finish_refuse -= 1;
            return Ok(Sent::Refused { code: Some("RFP021-E06".into()), why: "RFP021-E06 signature does not verify".into() });
        }
        let period = cli_period(&w);
        let sg = w.signers.get(&period).copied().unwrap_or(512);
        if sg < w.cap_below {
            return Ok(Sent::OverCap { signers: Some(sg), why: "Error: Execution exceeded its cycle budget of 10000000 cycles".into() });
        }
        w.jobs.insert(addr, vec![1]);
        apply_period(&mut w);
        Ok(Sent::Applied { tx: None, block: Some(12), fee: Some(9_500_000) })
    }
    /// The program's CloseJob: a Done job closes; an open one only once the store has moved.
    fn close_job(&mut self, job_id: &[u8; 32]) -> Result<Sent, Fail> {
        let mut w = self.0.borrow_mut();
        w.calls.push("close".into());
        if w.close_fail > 0 {
            w.close_fail -= 1;
            return Ok(Sent::Refused { code: None, why: "Error: error sending request for url (http://127.0.0.1:1/)".into() });
        }
        let addr = codec::job_address(&PROGRAM, job_id);
        let Some(st) = w.jobs.get(&addr).cloned() else {
            return Ok(Sent::Refused { code: None, why: "no job: Error: no job 0x… (PDA …): nothing sent".into() });
        };
        if st[0] == 0 && st[1..].starts_with(&store_bytes(&w.store)) {
            return Ok(Sent::Refused { code: Some("RFP021-E09".into()), why: "RFP021-E09 stale or replayed: the job is on the current store: it can still finish".into() });
        }
        w.jobs.remove(&addr);
        Ok(Sent::Applied { tx: None, block: Some(14), fee: Some(400_000) })
    }
}

#[derive(Clone)]
struct FakeClock(Rc<Cell<u64>>);
impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
}

fn world(store: St, eth: Finality) -> W {
    Rc::new(RefCell::new(World {
        store,
        eth,
        jobs: Default::default(),
        calls: vec![],
        fail_reads: 0,
        revert_next: false,
        served: Default::default(),
        begin_race: false,
        signers: Default::default(),
        cap_below: 0,
        finality_over_cap: None,
        close_fail: 0,
        finish_refuse: 0,
        signers_fail: 0,
    }))
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lcf-engine-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn follower(w: &W, clock: &FakeClock, jobs: &Path, operator: u8, max_defer_s: u64) -> (Follower<FakeChain, FakeBeacon, FakeCli, FakeClock>, Log) {
    let log = Log { sink: Some(Default::default()) };
    let f = Follower::new(
        Ids { program: PROGRAM, instance: INSTANCE, operator: [operator; 32] },
        FakeChain(w.clone()),
        FakeBeacon(w.clone()),
        FakeCli(w.clone()),
        clock.clone(),
        Policy { finality_interval_s: 1800, balance_floor: 1, ws_margin_s: 3600, ..Policy::default() },
        max_defer_s,
        60,
        jobs.to_path_buf(),
        Status::new(None, Value::Null),
        log.clone(),
    );
    (f, log)
}

/// Runs cycles until the follower waits for the poll or stops (at most `n` cycles).
fn run(f: &mut Follower<FakeChain, FakeBeacon, FakeCli, FakeClock>, clock: &FakeClock, n: usize) -> Next {
    let mut next = Next::At(0);
    for _ in 0..n {
        next = f.cycle();
        match next {
            Next::Stop(_) => return next,
            Next::At(t) if t > clock.0.get() + 50_000 => return next,
            Next::At(t) => clock.0.set(clock.0.get().max(t)),
        }
    }
    next
}

#[test]
fn catches_up_over_three_periods_from_the_chain_alone() {
    let start = St { slot: P * SLOTS_PER_PERIOD + 500, next: Some(P + 1), current: P, updates: 0 };
    let head = (P + 3) * SLOTS_PER_PERIOD + 200;
    let w = world(start, Finality { signature_slot: head + 64, finalized_slot: head });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(head + 70))));
    let (mut f, _) = follower(&w, &clock, &tmp("catchup"), 1, 0);
    run(&mut f, &clock, 20);
    assert_eq!(sends(&w), ["begin", "finish", "close", "begin", "finish", "close", "finality"], "period P+1 and P+2 rotate (each job closed once Done), then one finality update");
    let w = w.borrow();
    assert_eq!(w.store.slot, head);
    assert_eq!(w.store.current, P + 2, "two period updates rotated the committees, one verified handoff at a time");
    assert!(w.jobs.is_empty(), "no job left open");
}

#[test]
fn defers_each_update_and_skips_what_another_operator_applied() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base + 192 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 200))));
    let (mut f, log) = follower(&w, &clock, &tmp("defer"), 3, 600);
    let t0 = clock.0.get();
    let first = f.cycle();
    let Next::At(at) = first else { panic!("{first:?}") };
    let d = lc_follower::plan::deferral_s(&[3; 32], &INSTANCE, &format!("finality-after:{base}"), 600);
    assert_eq!(at, t0 + 1000 * d.min(60), "the deferral (or the next poll, if sooner) bounds the wait");
    assert!(sends(&w).is_empty(), "nothing sent before the deferral elapsed");
    // another operator applies the same update meanwhile (R9)
    w.borrow_mut().store.slot = base + 192;
    clock.0.set(t0 + 1000 * 601);
    f.cycle();
    assert!(sends(&w).is_empty(), "nothing sent: the store is up to date");
    assert!(log.sink.unwrap().lock().unwrap().iter().any(|e| e["event"] == "defer"));
    assert_eq!(f.status.snapshot()["state"], "following");
}

#[test]
fn the_re_read_right_before_sending_catches_a_race() {
    // A chain whose store moves between the cycle's first read and the send: a second operator.
    struct Racing(W, Cell<u32>);
    impl Chain for Racing {
        fn state(&self, a: &[u8; 32], p: &[u8; 32]) -> Result<Option<Vec<u8>>, Fail> {
            if *a == codec::store_address(&PROGRAM, &INSTANCE) {
                let n = self.1.get() + 1;
                self.1.set(n);
                if n == 2 {
                    let mut w = self.0.borrow_mut();
                    let fin = w.eth.finalized_slot;
                    w.store.slot = fin; // applied by someone else just now
                }
            }
            FakeChain(self.0.clone()).state(a, p)
        }
        fn balance(&self, a: &[u8; 32]) -> Result<u128, Fail> {
            FakeChain(self.0.clone()).balance(a)
        }
    }
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 300, finalized_slot: base + 290 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 300))));
    let log = Log { sink: Some(Default::default()) };
    let mut f = Follower::new(
        Ids { program: PROGRAM, instance: INSTANCE, operator: [1; 32] },
        Racing(w.clone(), Cell::new(0)),
        FakeBeacon(w.clone()),
        FakeCli(w.clone()),
        clock.clone(),
        Policy { finality_interval_s: 1800, balance_floor: 1, ws_margin_s: 3600, ..Policy::default() },
        0,
        60,
        tmp("race"),
        Status::new(None, Value::Null),
        log,
    );
    f.cycle();
    assert!(sends(&w).is_empty(), "R9: not sent, another party applied it");
    assert_eq!(f.status.snapshot()["counts"]["skipped_other"], 1);
}

#[test]
fn a_restart_finishes_the_open_job_instead_of_beginning_another() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: None, current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base + 190 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 200))));
    let jobs = tmp("restart");
    // the first process sends Begin, then dies before Finish
    {
        let (f, _) = follower(&w, &clock, &jobs, 1, 0);
        let raw = store_bytes(&w.borrow().store);
        let dir = f.job_dir(&raw, P);
        std::fs::create_dir_all(&dir).unwrap();
        FakeCli(w.clone()).period_begin(&dir).unwrap();
    }
    assert_eq!(sends(&w), ["begin"]);
    // a new process with no memory: reads the store, finds the job open on chain, finishes it
    let (mut f, _) = follower(&w, &clock, &jobs, 1, 0);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"], "R5: no second Begin; the Done job is closed at once");
    assert_eq!(w.borrow().store.next, Some(P + 1));
}

#[test]
fn a_job_another_operator_opened_is_finished_not_begun_again() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: None, current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base + 190 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 200))));
    // operator B began the job (its own journal); A has none
    let other = tmp("other-b");
    FakeCli(w.clone()).period_begin(&other).unwrap();
    let (mut a, _) = follower(&w, &clock, &tmp("other-a"), 2, 0);
    assert!(matches!(a.cycle(), Next::At(_)));
    assert_eq!(sends(&w), ["begin", "begin"], "A's Begin was refused before sending (the job exists); A waits instead of racing B's Finish");
    clock.0.set(clock.0.get() + 31_000);
    a.cycle(); // B never finished it: A does
    assert_eq!(sends(&w), ["begin", "begin", "finish", "close"]);
    assert_eq!(a.status.snapshot()["counts"]["skipped_other"], 1);
    assert_eq!(w.borrow().store.next, Some(P + 1));
}

#[test]
fn backs_off_on_read_failures_and_honours_retry_after() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 10, finalized_slot: base });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 10))));
    let (mut f, _) = follower(&w, &clock, &tmp("backoff"), 1, 0);
    w.borrow_mut().fail_reads = 3;
    let t = clock.0.get();
    assert_eq!(f.cycle(), Next::At(t + 45_000), "Retry-After 45 s over the first 30 s");
    assert_eq!(f.cycle(), Next::At(t + 60_000));
    assert_eq!(f.cycle(), Next::At(t + 120_000));
    assert!(matches!(f.cycle(), Next::At(_)));
    assert_eq!(f.status.snapshot()["state"], "following", "recovered by itself");
}

#[test]
fn stops_when_a_send_reverts_and_the_store_did_not_move() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 300, finalized_slot: base + 290 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 300))));
    let (mut f, _) = follower(&w, &clock, &tmp("revert"), 1, 0);
    w.borrow_mut().revert_next = true;
    assert!(matches!(f.cycle(), Next::Stop(_)));
    assert_eq!(f.status.snapshot()["state"], "stopped");
}

#[test]
fn stops_at_the_weak_subjectivity_bound() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 300, finalized_slot: base + 290 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 1348 * 32))));
    let (mut f, _) = follower(&w, &clock, &tmp("ws"), 1, 0);
    match f.cycle() {
        Next::Stop(why) => assert!(why.starts_with("RFP021-E04")),
        n => panic!("{n:?}"),
    }
    assert!(sends(&w).is_empty());
}

#[test]
fn a_new_epoch_during_the_deferral_keeps_the_same_deadline() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base + 192 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 200))));
    // operator 5's draw for this update, out of 600 s, is long enough to see two new epochs
    let op = (0u8..=255).find(|o| lc_follower::plan::deferral_s(&[*o; 32], &INSTANCE, &format!("finality-after:{base}"), 600) > 500).unwrap();
    let d = lc_follower::plan::deferral_s(&[op; 32], &INSTANCE, &format!("finality-after:{base}"), 600);
    let (mut f, _) = follower(&w, &clock, &tmp("epoch"), op, 600);
    let t0 = clock.0.get();
    f.cycle();
    for k in 1..=2u64 {
        // Ethereum finalizes another epoch while the follower waits
        w.borrow_mut().eth = Finality { signature_slot: base + 200 + 32 * k, finalized_slot: base + 192 + 32 * k };
        clock.0.set(t0 + k * 200_000);
        f.cycle();
        assert!(sends(&w).is_empty(), "still deferring after {k} new epoch(s)");
    }
    clock.0.set(t0 + d * 1000);
    f.cycle();
    assert_eq!(sends(&w), ["finality"], "sent once the first draw elapsed, to the newest finalized slot");
    assert_eq!(w.borrow().store.slot, base + 192 + 64);
}

/// Finding 3 of the 2026-11-19 review, with two operators: B's Begin loses the race to A's (same
/// update, same job id) and reverts. B must not stop; the job A opened is finished exactly once,
/// and both keep following.
#[test]
fn two_operators_racing_a_begin_neither_stops_and_the_job_is_finished_once() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: None, current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base + 190 });
    w.borrow_mut().begin_race = true;
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 200))));
    let (mut a, _) = follower(&w, &clock, &tmp("race-a"), 1, 0);
    let (mut b, _) = follower(&w, &clock, &tmp("race-b"), 2, 0);
    // A's Begin lands; A's Finish is not in yet when B's Begin goes out: model it by A's Begin alone
    let raw = store_bytes(&w.borrow().store);
    let a_dir = a.job_dir(&raw, P);
    std::fs::create_dir_all(&a_dir).unwrap();
    FakeCli(w.clone()).period_begin(&a_dir).unwrap();
    // B: its Begin is included and reverts; B does not stop
    let n = b.cycle();
    assert!(matches!(n, Next::At(_)), "B stopped: {n:?}");
    assert_eq!(b.status.snapshot()["counts"]["reverted"], 1);
    assert_ne!(b.status.snapshot()["state"], "stopped");
    assert_eq!(sends(&w), ["begin", "begin"]);
    // after the quiet wait one of them finishes the job; the other finds the store moved
    clock.0.set(clock.0.get() + 31_000);
    a.cycle();
    b.cycle();
    let calls = sends(&w);
    assert_eq!(calls.iter().filter(|c| *c == "finish").count(), 1, "{calls:?}");
    assert_eq!(w.borrow().store.next, Some(P + 1));
    assert_ne!(a.status.snapshot()["state"], "stopped");
    assert_ne!(b.status.snapshot()["state"], "stopped");
}

/// A reverted Begin whose job is NOT open afterwards (a real failure) still stops: no fee spent in
/// a loop.
#[test]
fn a_reverted_begin_with_no_open_job_still_stops() {
    struct Revert(W);
    impl Submitter for Revert {
        fn finality(&mut self) -> Result<Sent, Fail> {
            unreachable!()
        }
        fn period_begin(&mut self, dir: &Path) -> Result<Sent, Fail> {
            std::fs::write(dir.join("update.ssz"), b"never-opened").unwrap();
            self.0.borrow_mut().calls.push("begin".into());
            Ok(Sent::Reverted { tx: None, block: Some(9) })
        }
        fn period_finish(&mut self, _: &Path) -> Result<Sent, Fail> {
            unreachable!()
        }
        fn close_job(&mut self, _: &[u8; 32]) -> Result<Sent, Fail> {
            unreachable!()
        }
    }
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: None, current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base + 190 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 200))));
    let mut f = Follower::new(
        Ids { program: PROGRAM, instance: INSTANCE, operator: [1; 32] },
        FakeChain(w.clone()),
        FakeBeacon(w.clone()),
        Revert(w.clone()),
        clock.clone(),
        Policy { finality_interval_s: 1800, balance_floor: 1, ws_margin_s: 3600, ..Policy::default() },
        0,
        60,
        tmp("revert-begin"),
        Status::new(None, Value::Null),
        Log { sink: Some(Default::default()) },
    );
    assert!(matches!(f.cycle(), Next::Stop(_)));
}

/// Finding 9 of the 2026-11-19 review: the CLI's beacon API is behind the source that decided (the
/// store did not move): that is a backoff, not "another operator sent it".
#[test]
fn a_cli_beacon_behind_the_deciding_source_backs_off_not_skipped_other() {
    struct Behind(W);
    impl Submitter for Behind {
        fn finality(&mut self) -> Result<Sent, Fail> {
            self.0.borrow_mut().calls.push("finality".into());
            Ok(Sent::Refused { code: None, why: "not newer: the beacon node's finality update finalizes slot 5, not after the store's 5".into() })
        }
        fn period_begin(&mut self, _: &Path) -> Result<Sent, Fail> {
            unreachable!()
        }
        fn period_finish(&mut self, _: &Path) -> Result<Sent, Fail> {
            unreachable!()
        }
        fn close_job(&mut self, _: &[u8; 32]) -> Result<Sent, Fail> {
            unreachable!()
        }
    }
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 300, finalized_slot: base + 290 });
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 300))));
    let t0 = clock.0.get();
    let mut f = Follower::new(
        Ids { program: PROGRAM, instance: INSTANCE, operator: [1; 32] },
        FakeChain(w.clone()),
        FakeBeacon(w.clone()),
        Behind(w.clone()),
        clock.clone(),
        Policy { finality_interval_s: 1800, balance_floor: 1, ws_margin_s: 3600, ..Policy::default() },
        0,
        60,
        tmp("behind"),
        Status::new(None, Value::Null),
        Log { sink: Some(Default::default()) },
    );
    assert_eq!(f.cycle(), Next::At(t0 + 30_000));
    assert_eq!(f.status.snapshot()["counts"]["skipped_other"], 0);
    assert_eq!(f.status.snapshot()["state"], "backoff");
}

// ---- lc-handoff.sh's public-only rules (test_lc_handoff.py, 2026-12-21) ----

/// A store early in period P (about 25 h left), next committee unknown, Ethereum not past it.
fn early() -> (St, Finality, u64) {
    let base = P * SLOTS_PER_PERIOD + 500;
    (St { slot: base, next: None, current: P, updates: 0 }, Finality { signature_slot: base + 200, finalized_slot: base }, slot_ms(base + 200))
}

/// The same in the period's last 6 h (about 4.7 h left).
fn late() -> (St, Finality, u64) {
    let s = (P + 1) * SLOTS_PER_PERIOD - 1500;
    (St { slot: s, next: None, current: P, updates: 0 }, Finality { signature_slot: s + 100, finalized_slot: s }, slot_ms(s + 100))
}

fn detail(f: &Follower<FakeChain, FakeBeacon, FakeCli, FakeClock>) -> String {
    f.status.snapshot()["detail"].as_str().unwrap_or("").to_owned()
}

#[test]
fn public_only_waits_for_more_signers_inside_the_period() {
    let (st, eth, now) = early();
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 455);
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let (mut f, log) = follower(&w, &clock, &tmp("min-signers"), 1, 0);
    f.cycle();
    assert!(sends(&w).is_empty(), "no Begin under MIN_SIGNERS with the period's end more than 6 h away");
    assert!(detail(&f).contains(&format!("period {P}: waiting for an update with more signers (455/512, under 470")), "{}", detail(&f));
    assert!(f.status.snapshot()["period_wait"].is_string());
    // enough signers now (read again once the cached count is 10 min old): the Begin goes out
    w.borrow_mut().signers.insert(P, 480);
    clock.0.set(now + lc_follower::engine::SIGNERS_TTL_MS + 1000);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"]);
    assert_eq!(w.borrow().store.next, Some(P + 1));
    let events: Vec<Value> = log.sink.unwrap().lock().unwrap().clone();
    assert_eq!(events.iter().filter(|e| e["event"] == "period_wait").count(), 1, "the wait is logged once, not every poll");
}

#[test]
fn public_only_sends_once_the_period_is_almost_over() {
    let (st, eth, now) = late();
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 455);
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let (mut f, _) = follower(&w, &clock, &tmp("margin"), 1, 0);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"], "in the period's last 6 h the Begin goes out under MIN_SIGNERS");
}

#[test]
fn public_only_finish_over_the_cap_closes_the_job_and_sends_no_new_begin() {
    let (st, eth, now) = late();
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 450);
    w.borrow_mut().cap_below = 462;
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let jobs = tmp("capped");
    let (mut f, _) = follower(&w, &clock, &jobs, 1, 0);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish"]);
    assert_eq!(f.capped_at(P), Some(450), "capped-p{P} holds the Finish's signers");
    assert_eq!(std::fs::read_to_string(jobs.join(format!("capped-p{P}"))).unwrap().trim(), "450");
    assert_eq!(f.open_jobs().len(), 1, "the job is queued for closing");
    assert!(detail(&f).contains("Finish over the cycle cap (450/512 signers) and no private path"), "{}", detail(&f));
    assert!(!std::fs::read_dir(&jobs).unwrap().any(|e| e.unwrap().path().is_dir()), "its directory is gone: no Finish of it again");
    assert_eq!(f.status.snapshot()["state"], "following", "not a failure");
    // the same (or a worse) update: nothing is sent, cycle after cycle; the job stays queued (the
    // program closes a job only once the store has moved)
    for k in 1..=3u64 {
        if k == 2 {
            w.borrow_mut().signers.insert(P, 440);
        }
        clock.0.set(now + k * (lc_follower::engine::SIGNERS_TTL_MS + 1000));
        f.cycle();
        assert_eq!(sends(&w), ["begin", "finish"], "no new Begin, no close yet (cycle {k})");
        assert!(detail(&f).contains("not more than the 450/512"), "{}", detail(&f));
    }
    // a better update: one new Begin, its Finish lands, and both jobs close
    w.borrow_mut().signers.insert(P, 470);
    w.borrow_mut().served.insert(P, b"a better update".to_vec());
    clock.0.set(now + 4 * (lc_follower::engine::SIGNERS_TTL_MS + 1000));
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "begin", "finish", "close", "close"]);
    assert_eq!(w.borrow().store.next, Some(P + 1));
    assert!(w.borrow().jobs.is_empty(), "the capped job (now stale) and the done one are both closed");
    assert!(f.open_jobs().is_empty());
    assert_eq!(f.capped_at(P), None);
}

#[test]
fn a_capped_period_that_ends_without_a_better_update_needs_a_look() {
    let (st, eth, now) = late();
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 450);
    w.borrow_mut().cap_below = 462;
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let (mut f, _) = follower(&w, &clock, &tmp("look"), 1, 0);
    f.cycle();
    let end = (P + 1) * SLOTS_PER_PERIOD;
    w.borrow_mut().eth = Finality { signature_slot: end + 40, finalized_slot: end - 1500 };
    clock.0.set(slot_ms(end + 50));
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish"]);
    assert!(detail(&f).contains("NEEDS A LOOK"), "{}", detail(&f));
    assert_eq!(f.status.snapshot()["needs_look"], true);
}

#[test]
fn finish_applied_closes_its_job_and_a_failed_close_is_retried() {
    let (st, eth, now) = late();
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 490);
    w.borrow_mut().close_fail = 1;
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let jobs = tmp("close");
    let (mut f, log) = follower(&w, &clock, &jobs, 1, 0);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"]);
    assert_eq!(f.open_jobs().len(), 1, "the failed close keeps the job queued");
    assert_ne!(f.status.snapshot()["state"], "backoff", "a failed close is no failure of the follower");
    clock.0.set(now + 31_000);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"], "not retried at once");
    clock.0.set(now + lc_follower::engine::CLOSE_RETRY_MS + 1000);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close", "close"]);
    assert!(f.open_jobs().is_empty() && w.borrow().jobs.is_empty());
    // a job the chain no longer holds is dropped from the list, with no CLI run
    std::fs::write(jobs.join("open-jobs"), format!("0x{}\n", "11".repeat(32))).unwrap();
    clock.0.set(now + lc_follower::engine::CLOSE_RETRY_MS + 32_000);
    f.cycle();
    assert!(f.open_jobs().is_empty());
    assert_eq!(sends(&w).iter().filter(|c| *c == "close").count(), 2);
    assert!(log.sink.unwrap().lock().unwrap().iter().any(|e| e["event"] == "closed" && e["why"] == "already closed"));
}

#[test]
fn with_the_period_gated_a_finality_update_in_the_store_s_own_period_still_goes() {
    let (st, mut eth, now) = early();
    eth.finalized_slot = st.slot + 160; // past the 30 min interval
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 455);
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let (mut f, _) = follower(&w, &clock, &tmp("gated-finality"), 1, 0);
    f.cycle();
    assert_eq!(sends(&w), ["finality"], "the Begin waits; the store's finality still moves");
    assert_eq!(w.borrow().store.slot, eth.finalized_slot);
}

#[test]
fn a_finality_update_over_the_cap_waits_an_epoch_and_is_no_failure() {
    let base = P * SLOTS_PER_PERIOD + 500;
    let w = world(St { slot: base, next: Some(P + 1), current: P, updates: 0 }, Finality { signature_slot: base + 300, finalized_slot: base + 290 });
    w.borrow_mut().finality_over_cap = Some(440);
    let clock = FakeClock(Rc::new(Cell::new(slot_ms(base + 300))));
    let t0 = clock.0.get();
    let (mut f, _) = follower(&w, &clock, &tmp("finality-cap"), 1, 0);
    assert_eq!(f.cycle(), Next::At(t0 + 60_000), "the next poll, no backoff");
    assert_eq!(f.status.snapshot()["state"], "following");
    assert_eq!(f.status.snapshot()["counts"]["over_cap"], 1);
    clock.0.set(t0 + 61_000);
    f.cycle();
    assert_eq!(sends(&w), ["finality"], "not tried again within the epoch");
    w.borrow_mut().finality_over_cap = None;
    clock.0.set(t0 + lc_follower::engine::EPOCH_MS + 1000);
    f.cycle();
    assert_eq!(sends(&w), ["finality", "finality"], "a later finality update, an epoch on");
    assert_eq!(w.borrow().store.slot, base + 290);
}

#[test]
fn a_pending_finish_refused_twice_is_dropped_and_not_finished_again() {
    let (st, eth, now) = late();
    let w = world(st, eth);
    w.borrow_mut().finish_refuse = 2;
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let (mut f, _) = follower(&w, &clock, &tmp("dropped"), 1, 0);
    f.cycle();
    assert_eq!(f.status.snapshot()["state"], "backoff", "retried next time");
    clock.0.set(now + 30_000);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "finish"]);
    assert!(detail(&f).contains("refused again") && detail(&f).contains("dropped"), "{}", detail(&f));
    assert_eq!(f.open_jobs().len(), 1);
    // the beacon still serves that update: its Begin is refused (the job exists), and it is not finished
    clock.0.set(now + 61_000);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "finish", "begin"]);
    assert!(detail(&f).contains("whose job was dropped"), "{}", detail(&f));
}

#[test]
fn a_begin_already_in_is_finished_whatever_the_gate_says() {
    let (st, eth, now) = early();
    let w = world(st, eth);
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let jobs = tmp("pending-gated");
    // a Begin went in (480 signers then), and the process died before its Finish
    {
        let (f, _) = follower(&w, &clock, &jobs, 1, 0);
        let raw = store_bytes(&w.borrow().store);
        let dir = f.job_dir(&raw, P);
        std::fs::create_dir_all(&dir).unwrap();
        FakeCli(w.clone()).period_begin(&dir).unwrap();
    }
    // Ethereum's best update now reads 455, with the period's end a day away: the gate would wait,
    // but the open job is finished first (lc-handoff.sh: pending-period before the gate)
    w.borrow_mut().signers.insert(P, 455);
    let (mut f, _) = follower(&w, &clock, &jobs, 1, 0);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"]);
    assert_eq!(w.borrow().store.next, Some(P + 1));
    assert!(f.status.snapshot()["period_wait"].is_null());
}

#[test]
fn a_failed_signer_read_keeps_the_last_count_and_the_gate_shut() {
    let (st, eth, now) = early();
    let w = world(st, eth);
    w.borrow_mut().signers.insert(P, 455);
    let clock = FakeClock(Rc::new(Cell::new(now)));
    let (mut f, _) = follower(&w, &clock, &tmp("signers-429"), 1, 0);
    f.cycle();
    assert!(sends(&w).is_empty());
    // the count is due again, and the beacon answers 429: still 455, no Begin
    w.borrow_mut().signers_fail = 1;
    clock.0.set(now + lc_follower::engine::SIGNERS_TTL_MS + 1000);
    f.cycle();
    assert!(sends(&w).is_empty(), "a failed read does not open the gate");
    assert!(detail(&f).contains("455/512"), "{}", detail(&f));
    // the next read succeeds (the old count kept its time, so it is asked again at once)
    w.borrow_mut().signers.insert(P, 480);
    clock.0.set(now + lc_follower::engine::SIGNERS_TTL_MS + 61_000);
    f.cycle();
    assert_eq!(sends(&w), ["begin", "finish", "close"]);
}
