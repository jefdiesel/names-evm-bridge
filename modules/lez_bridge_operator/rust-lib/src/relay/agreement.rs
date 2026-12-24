//! The port against `relayer.py`: `testdata/claim_relay/agreement.json` (written by `make-agreement.py` from the
//! Python's own decisions in its tests' scenarios) replayed on [`Relay`] with the same fakes. Every reply must be the
//! same, texts included, and so must the records, the windows and the CLI calls after each step. A step marked
//! `deviates` is where the posting rule decides otherwise on purpose: its Rust reply is checked, and the scenario is
//! not compared with the Python after it (`tests.rs` covers those paths).

use super::core::*;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

pub struct FakeChain {
    pub nonces: RefCell<BTreeMap<String, u64>>,
    pub blocks: RefCell<BTreeMap<String, u64>>,
    pub spent: RefCell<BTreeSet<String>>,
    pub fail: Cell<bool>,
    pub now: Cell<u64>,
    pub day: u64,
    pub block_s: u64,
}

impl FakeChain {
    pub fn new(day: u64, block_s: u64) -> Self {
        Self {
            nonces: RefCell::default(),
            blocks: RefCell::default(),
            spent: RefCell::default(),
            fail: Cell::new(false),
            now: Cell::new(day),
            day,
            block_s,
        }
    }

    pub fn n(&self, account: &str) -> u64 {
        self.nonces.borrow().get(account).copied().unwrap_or(0)
    }

    pub fn land(&self, payer: &str, h: &str, block: u64) {
        self.blocks.borrow_mut().insert(h.to_owned(), block);
        for a in [payer, "Claimer1"] {
            let n = self.n(a) + 1;
            self.nonces.borrow_mut().insert(a.to_owned(), n);
        }
    }
}

impl RelayChain for FakeChain {
    fn nonce(&self, account: &str) -> Result<u64, String> {
        if self.fail.get() {
            return Err("connection refused".into());
        }
        Ok(self.n(account))
    }
    fn tx_block(&self, hash: &str) -> Result<Option<u64>, String> {
        if self.fail.get() {
            return Err("connection refused".into());
        }
        Ok(self.blocks.borrow().get(hash).copied())
    }
    fn height(&self) -> Result<u64, String> {
        if self.fail.get() {
            return Err("connection refused".into());
        }
        Ok(100 + self.now.get().saturating_sub(self.day) / self.block_s)
    }
    fn nullifier_spent(&self, nullifier: &str) -> Result<bool, String> {
        if self.fail.get() {
            return Err("connection refused".into());
        }
        Ok(self.spent.borrow().contains(nullifier))
    }
}

/// `FakeCli` and `FakeBurnCli` of test_relayer.py, one per kind.
pub struct FakeCli<'a> {
    pub chain: &'a FakeChain,
    pub payer: String,
    pub nf: RefCell<String>,
    pub exit: RefCell<String>,
    pub check: RefCell<Value>,
    pub submit: RefCell<Value>,
    pub bcheck: RefCell<Value>,
    pub bsubmit: RefCell<Value>,
    pub calls: RefCell<Vec<bool>>,
    pub burn_calls: RefCell<Vec<bool>>,
}

impl<'a> FakeCli<'a> {
    pub fn new(chain: &'a FakeChain, payer: &str) -> Self {
        Self {
            chain,
            payer: payer.to_owned(),
            nf: RefCell::new(format!("0x{}", "11".repeat(32))),
            exit: RefCell::new(format!("0x{}", "e1".repeat(32))),
            check: RefCell::new(Value::Null),
            submit: RefCell::new(Value::Null),
            bcheck: RefCell::new(Value::Null),
            bsubmit: RefCell::new(Value::Null),
            calls: RefCell::default(),
            burn_calls: RefCell::default(),
        }
    }

    pub fn hash(&self) -> String {
        format!("e{}", &self.nf.borrow()[3..66])
    }

    pub fn burn_hash(&self) -> String {
        format!("b{}", &self.exit.borrow()[3..66])
    }

    fn base(&self) -> Value {
        json!({"ok": true, "nullifier": *self.nf.borrow(), "commitment": format!("0x{}", "cc".repeat(32)), "claimer": "Claimer1",
               "leaf_index": 3, "gas_limit": 190210, "max_fee": "1700000", "cycles": 152168, "payer_balance": "100000000",
               "payer_nonce": self.chain.n(&self.payer).to_string(), "claimer_nonce": self.chain.n("Claimer1").to_string()})
    }

    fn burn_base(&self) -> Value {
        json!({"ok": true, "kind": "burn", "exit_commitment": *self.exit.borrow(), "burner": "Claimer1",
               "eth_token": format!("0x{}", "00".repeat(20)), "denom": "10000000000000000", "gas_limit": 120000, "max_fee": "1700000",
               "cycles": 90000, "payer_balance": "100000000", "payer_nonce": self.chain.n(&self.payer).to_string(),
               "burner_nonce": self.chain.n("Claimer1").to_string()})
    }
}

fn truthy_obj(v: &Value) -> bool {
    v.as_object().is_some_and(|o| !o.is_empty())
}

impl Cosign for FakeCli<'_> {
    fn run(&self, _tx: &str, submit: bool, kind: Kind) -> Value {
        let (calls, check, sub, base, hash) = match kind {
            Kind::Claim => (&self.calls, &self.check, &self.submit, self.base(), self.hash()),
            Kind::Burn => (&self.burn_calls, &self.bcheck, &self.bsubmit, self.burn_base(), self.burn_hash()),
        };
        calls.borrow_mut().push(submit);
        if !submit && truthy_obj(&check.borrow()) {
            return check.borrow().clone();
        }
        if submit {
            if truthy_obj(&sub.borrow()) {
                return sub.borrow().clone();
            }
            let mut b = base;
            b["tx_hash"] = json!(hash);
            return b;
        }
        base
    }
}

#[derive(Default)]
pub struct MemStore {
    pub saved: RefCell<Vec<State>>,
}

impl Store for MemStore {
    fn save(&self, s: &State) -> Result<(), String> {
        self.saved.borrow_mut().push(s.clone());
        Ok(())
    }
}

#[derive(Default)]
pub struct MemLog {
    pub lines: RefCell<Vec<(String, Value)>>,
}

impl RelayLog for MemLog {
    fn log(&self, event: &str, fields: Value) {
        self.lines.borrow_mut().push((event.to_owned(), fields));
    }
}

#[derive(Default)]
pub struct CountKeys(pub Cell<u64>);

impl KeySource for CountKeys {
    fn new_key(&self) -> Result<String, String> {
        self.0.set(self.0.get() + 1);
        Ok(format!("{:064x}", self.0.get()))
    }
}

/// The same projection as make-agreement.py's `proj` (`stale` is the port's name for the Python's stuck
/// `uncertain`).
pub fn proj(s: &State, cli: &FakeCli) -> Value {
    let records: serde_json::Map<String, Value> = s
        .nullifiers
        .iter()
        .map(|(k, g)| {
            let status = if g.status == Status::Stale { "uncertain" } else { g.status.as_str() };
            (
                k.clone(),
                json!({"status": status, "relays": g.relays, "drops": g.drops, "tx_hash": g.tx_hash, "txs": g.txs,
                       "block": g.block, "tagged": g.ip_tag.is_some()}),
            )
        })
        .collect();
    let mut clients: Vec<[usize; 3]> = s.window.ips.values().map(|e| [e.c.len(), e.r.len(), e.b.len()]).collect();
    clients.sort();
    json!({"records": records, "inflight": s.inflight, "relayed": s.window.relayed.len(), "burned": s.window.burned.len(),
           "clients": clients, "ipkeys": s.ipkeys.len(), "calls": *cli.calls.borrow(), "burn_calls": *cli.burn_calls.borrow()})
}

pub fn settings_of(v: &Value) -> Settings {
    let u = |k: &str| v[k].as_u64().unwrap_or_else(|| panic!("settings.{k}"));
    let mut s = Settings::new(v["payer"].as_str().expect("payer"), "BRIDGE");
    s.daily_max = u("daily_max") as usize;
    s.ip_daily_max = u("ip_daily_max") as usize;
    s.max_relays = u("max_relays") as u32;
    s.ip_daily_checks = u("ip_daily_checks") as usize;
    s.min_payer_balance = u128::from(u("min_payer_balance"));
    s.max_drops = u("max_drops") as u32;
    s.retry_after_s = u("retry_after_s");
    s.busy_retry_s = u("busy_retry_s");
    s.reconcile_every_s = u("reconcile_every_s");
    s.drop_confirm_blocks = u("drop_confirm_blocks");
    s.repost_after_blocks = u("repost_after_blocks");
    s.burn_daily_max = u("burn_daily_max") as usize;
    s.ip_daily_burns = u("ip_daily_burns") as usize;
    s.max_tx_bytes = u("max_tx_bytes") as usize;
    s.max_reposts = u("max_reposts") as u32;
    s.burns = v["burns"].as_bool().expect("burns");
    s.desk_only = v["desk_only"].as_bool().expect("desk_only");
    s
}

fn set_answer(cell: &RefCell<Value>, v: Option<&Value>) {
    if let Some(v) = v {
        *cell.borrow_mut() = v.clone();
    }
}

/// Replays one scenario; returns the steps compared with the Python.
fn replay(run: &Value) -> usize {
    let name = run["name"].as_str().unwrap();
    let sv = &run["settings"];
    let mut set = settings_of(sv);
    let chain = FakeChain::new(sv["day"].as_u64().unwrap(), sv["block_s"].as_u64().unwrap());
    let cli = FakeCli::new(&chain, &set.payer);
    let (store, log, keys) = (MemStore::default(), MemLog::default(), CountKeys::default());
    let mut relay = Relay::new(State::default());
    let mut compared = 0;
    for (i, step) in run["steps"].as_array().unwrap().iter().enumerate() {
        let at = format!("{name} step {i} ({})", step["op"]);
        match step["op"].as_str().unwrap() {
            "cli" => {
                if let Some(nf) = step["nf"].as_str() {
                    *cli.nf.borrow_mut() = nf.to_owned();
                }
                set_answer(&cli.check, step.get("check_answer"));
                set_answer(&cli.submit, step.get("submit_answer"));
            }
            "burn_cli" => {
                if let Some(e) = step["exit"].as_str() {
                    *cli.exit.borrow_mut() = e.to_owned();
                }
                set_answer(&cli.bcheck, step.get("check_answer"));
                set_answer(&cli.bsubmit, step.get("submit_answer"));
            }
            "nonces" => {
                for (a, n) in step["set"].as_object().unwrap() {
                    chain.nonces.borrow_mut().insert(a.clone(), n.as_u64().unwrap());
                }
            }
            "block" => {
                chain.blocks.borrow_mut().insert(step["hash"].as_str().unwrap().into(), step["block"].as_u64().unwrap());
            }
            "land" => chain.land(&set.payer, step["hash"].as_str().unwrap(), step["block"].as_u64().unwrap()),
            "fail" => chain.fail.set(step["on"].as_bool().unwrap()),
            "desk_only" => set.desk_only = step["on"].as_bool().unwrap(),
            "set" => set.drop_confirm_blocks = step["drop_confirm_blocks"].as_u64().unwrap(),
            "prune" => {
                relay.prune(step["now"].as_u64().unwrap());
                assert_eq!(proj(&relay.state, &cli), step["after"], "{at}: state after");
                compared += 1;
            }
            op @ ("handle" | "burn") => {
                let now = step["now"].as_u64().unwrap();
                chain.now.set(now);
                let desk: BTreeSet<String> =
                    step["desk"].as_array().map(|a| a.iter().map(|x| x.as_str().unwrap().to_owned()).collect()).unwrap_or_default();
                let desk_fn = move || desk.clone();
                let cx = Ctx { set: &set, cli: &cli, chain: &chain, store: &store, log: &log, keys: &keys, desk: &desk_fn };
                let (body, ip) = (step["body"].as_str().unwrap(), step["ip"].as_str().unwrap());
                let out = if op == "handle" { relay.handle(&cx, body, ip, now) } else { relay.handle_burn(&cx, body, ip, now) };
                if step.get("deviates").is_some() {
                    assert_eq!(out, step["rust_expect"], "{at}: the port's own answer ({})", step["deviates"]);
                    return compared;
                }
                assert_eq!(out, step["expect"], "{at}: reply");
                assert_eq!(proj(&relay.state, &cli), step["after"], "{at}: state after");
                compared += 1;
            }
            other => panic!("{at}: unknown op {other}"),
        }
    }
    compared
}

#[test]
fn every_scenario_of_relayer_py_decides_the_same() {
    let text = include_str!("../../testdata/claim_relay/agreement.json");
    let v: Value = serde_json::from_str(text).unwrap();
    let runs = v["runs"].as_array().unwrap();
    assert!(runs.len() >= 30, "{} scenarios", runs.len());
    let compared: usize = runs.iter().map(replay).sum();
    assert!(compared >= 100, "{compared} steps compared");
}
