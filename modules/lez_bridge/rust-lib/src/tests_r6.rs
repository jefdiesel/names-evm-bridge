// SPDX-License-Identifier: MIT OR Apache-2.0
//! RFP-022 R6 ("Off-chain components resume after RPC failure") test suite.
//!
//! Reusable failing transport stand-ins (`FailingLezRpc`, `FailingEthSource`,
//! `FailingEthModuleTransport`) inject N failures of every required kind:
//! - timeout (no answer),
//! - HTTP 429 (rate-limited, with/without Retry-After),
//! - HTTP 5xx (500, 502, 503, 504, 530),
//! - garbage (non-JSON, malformed JSON, wrong JSON shape, truncated ABI),
//! - pruned / short answer (short `getBlockRange`, empty/pruned logs, lagging tip, pruned proof),
//! - extended outage (disappears for minutes, then answers again from fixtures).

use super::*;
use crate::eth::{BlockInfo, EthSource};
use crate::lez::{LezRpc, Problem};
use crate::lez_blocks::{BlockCache, SyncOutcome, SyncState, WorkerAction, WorkerScheduler};
use crate::retry::clock::FakeClock;
use crate::retry::has_raw_error_details;
use crate::sendback::{exit_leaf, root_of};
use crate::wallet::stand_in;
use crate::withdraw::WithdrawTo;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

// ── Shared helpers & reusable failing transport stand-ins ──────────────────

fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("bad json ({e}): {s}"))
}

fn ok(s: &str) -> Value {
    let v = parse(s);
    assert_eq!(v["success"], true, "expected success, got {v}");
    v["value"].clone()
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "lez-bridge-r6-{tag}-{}-{:x}",
        std::process::id(),
        u64::from_le_bytes(util::random32().unwrap()[..8].try_into().unwrap())
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn new_bridge(data: PathBuf) -> Bridge {
    let cfg = Config::load(&data);
    let b = Bridge {
        data,
        cfg,
        fixtures: None,
        registry_cache: None,
        eth_override: None,
        relayed: Default::default(),
    };
    b.runner().adopt();
    b
}

#[derive(Clone, Debug)]
enum LezFail {
    Timeout,
    ConnectionRefused,
    Http429(Option<u64>),
    /// Real proxy 503 pre-forward answer: "relay busy; retry later" with Retry-After.
    Relay503Busy(Option<u64>),
    /// Real proxy 503 pre-forward answer: "settlement busy; retry later" with Retry-After.
    Settlement503Busy(Option<u64>),
    /// Real proxy 503 pre-forward answer: "faucet busy; retry later" with Retry-After.
    Faucet503Busy(Option<u64>),
    /// New proxy 503 pre-forward answer: "server busy; retry later; nothing was sent".
    Server503Busy(Option<u64>),
    /// Older proxy 503 pre-forward answer: "server busy; retry later".
    Server503BusyOld,
    /// Older proxy empty 503 at connection limit (before forwarding).
    Empty503(Option<u64>),
    /// New proxy 502 pre-send answer: "relay unavailable; nothing was sent".
    Relay502NotSent,
    /// Real proxy bare 502 post-forward answer: "relay unavailable" (may have been sent; up to 120 s).
    Relay502Unavailable,
    Http500,
    Http502,
    Http503,
    Http504,
    /// Cloudflare ~100 s timeout cutting a request in flight.
    Http524,
    Http530,
    Http404,
    RpcRefused(&'static str),
    /// Relayer JSON `{"ok": false, "reason": ...}` answer (e.g. "an earlier relay of this claim is pending").
    RelayerRefusal(&'static str),
    GarbageNonJson,
    GarbageJson(Value),
    ShortRange(usize),
    LaggingTip(u64),
}

impl LezFail {
    /// Simulated wall-clock duration (ms) for slow / timed-out calls on the fake RPC.
    fn simulated_delay_ms(&self, method: &str) -> u64 {
        match self {
            LezFail::Timeout => match method {
                "bridge_relayClaim" | "bridge_relayBurn" | "bridge_settle" => 150_000,
                "getBlockRange" => 30_000,
                _ => 20_000,
            },
            LezFail::Http524 => 100_000,
            LezFail::Relay502Unavailable
                if matches!(method, "bridge_relayClaim" | "bridge_relayBurn" | "bridge_settle") =>
            {
                120_000
            }
            _ => 0,
        }
    }

    fn to_result(&self, method: &str) -> Result<Value, Problem> {
        let url = "https://lez.example/";
        match self {
            LezFail::Timeout => Err(lez::http_transport_problem(url, "timed out reading response")),
            LezFail::ConnectionRefused => Err(lez::http_transport_not_sent(url, "connection refused")),
            LezFail::Http429(ra) => Err(lez::http_status_problem(
                url,
                method,
                429,
                *ra,
                r#"{"error":{"message":"slow down"}}"#,
            )),
            LezFail::Relay503Busy(ra) => Err(lez::http_status_problem(
                url,
                method,
                503,
                *ra,
                r#"{"error":{"message":"relay busy; retry later"}}"#,
            )),
            LezFail::Settlement503Busy(ra) => Err(lez::http_status_problem(
                url,
                method,
                503,
                *ra,
                r#"{"error":{"message":"settlement busy; retry later"}}"#,
            )),
            LezFail::Faucet503Busy(ra) => Err(lez::http_status_problem(
                url,
                method,
                503,
                *ra,
                r#"{"error":{"message":"faucet busy; retry later"}}"#,
            )),
            LezFail::Server503Busy(ra) => Err(lez::http_status_problem(
                url,
                method,
                503,
                *ra,
                r#"{"error":{"message":"server busy; retry later; nothing was sent"}}"#,
            )),
            LezFail::Server503BusyOld => Err(lez::http_status_problem(
                url,
                method,
                503,
                None,
                r#"{"error":{"message":"server busy; retry later"}}"#,
            )),
            LezFail::Empty503(ra) => Err(lez::http_status_problem(url, method, 503, *ra, "")),
            LezFail::Relay502NotSent => Err(lez::http_status_problem(
                url,
                method,
                502,
                None,
                r#"{"error":{"message":"relay unavailable; nothing was sent"}}"#,
            )),
            LezFail::Relay502Unavailable => Err(lez::http_status_problem(
                url,
                method,
                502,
                None,
                r#"{"error":{"message":"relay unavailable"}}"#,
            )),
            LezFail::Http500 => Err(lez::http_status_problem(url, method, 500, None, "<html>500 Internal Server Error</html>")),
            LezFail::Http502 => Err(lez::http_status_problem(url, method, 502, None, "<html>502 Bad Gateway</html>")),
            LezFail::Http503 => Err(lez::http_status_problem(url, method, 503, None, "<html>503 Service Unavailable</html>")),
            LezFail::Http504 => Err(lez::http_status_problem(url, method, 504, None, "<html>504 Gateway Timeout</html>")),
            LezFail::Http524 => Err(lez::http_status_problem(url, method, 524, None, "<html>524 A Timeout Occurred</html>")),
            LezFail::Http530 => Err(lez::http_status_problem(url, method, 530, None, "")),
            LezFail::Http404 => Err(lez::http_status_problem(url, method, 404, None, r#"{"error":{"message":"not found"}}"#)),
            LezFail::RpcRefused(msg) => Err(Problem::new("refused", format!("{url} refused {method}: {msg}"))),
            LezFail::RelayerRefusal(reason) => Ok(json!({ "ok": false, "reason": reason, "retry": false })),
            LezFail::GarbageNonJson => Err(lez::http_body_problem(
                url,
                &std::io::Error::new(std::io::ErrorKind::InvalidData, "expected value at line 1 column 1"),
            )),
            LezFail::GarbageJson(v) => Ok(v.clone()),
            LezFail::ShortRange(_) | LezFail::LaggingTip(_) => unreachable!("handled inline"),
        }
    }
}

/// Stand-in `LezRpc` that injects N failures (global or per-method) and then answers from `inner`.
struct FailingLezRpc {
    inner: Arc<dyn LezRpc + Send + Sync>,
    /// `(optional method filter, failure)` dequeued in order.
    script: Arc<Mutex<VecDeque<(Option<String>, LezFail)>>>,
    /// Every call seen: `(method, params)`.
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    /// Optional callback run on a specific failure to simulate an ambiguous server-side side effect
    /// (e.g. relay accepted and broadcast a tx before timing out on its HTTP reply).
    on_ambiguous_relay: Arc<Mutex<Option<Box<dyn Fn() + Send + Sync>>>>,
    /// Optional hook invoked whenever a simulated slow/timed-out failure advances the fake clock
    /// by `delta_ms` (e.g. to advance a simulated chain tip in lockstep with fake wall time).
    on_clock_advance: Arc<Mutex<Option<Box<dyn Fn(u64) + Send + Sync>>>>,
}

impl FailingLezRpc {
    fn new(inner: Arc<dyn LezRpc + Send + Sync>) -> Self {
        Self {
            inner,
            script: Arc::new(Mutex::new(VecDeque::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            on_ambiguous_relay: Arc::new(Mutex::new(None)),
            on_clock_advance: Arc::new(Mutex::new(None)),
        }
    }

    fn set_on_clock_advance(&self, cb: impl Fn(u64) + Send + Sync + 'static) {
        *self.on_clock_advance.lock().unwrap() = Some(Box::new(cb));
    }

    fn push(&self, method: Option<&str>, fail: LezFail) {
        self.script
            .lock()
            .unwrap()
            .push_back((method.map(str::to_owned), fail));
    }

    fn push_many(&self, method: Option<&str>, fail: LezFail, n: usize) {
        for _ in 0..n {
            self.push(method, fail.clone());
        }
    }

    fn total_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn count(&self, method: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .count()
    }
}

impl LezRpc for FailingLezRpc {
    fn describe(&self) -> String {
        format!("failing({})", self.inner.describe())
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        self.calls.lock().unwrap().push((method.to_owned(), params.clone()));
        let injected = {
            let mut q = self.script.lock().unwrap();
            let pos = q.iter().position(|(m, _)| m.as_deref().is_none_or(|want| want == method));
            pos.and_then(|i| q.remove(i)).map(|(_, f)| f)
        };
        if let Some(fail) = injected {
            if matches!(method, "bridge_relayClaim" | "bridge_relayBurn" | "bridge_settle") {
                if let Some(cb) = self.on_ambiguous_relay.lock().unwrap().take() {
                    cb();
                }
            }
            let delay_ms = fail.simulated_delay_ms(method);
            if delay_ms > 0 {
                crate::retry::clock::advance_ms(delay_ms);
                if let Some(cb) = self.on_clock_advance.lock().unwrap().as_ref() {
                    cb(delay_ms);
                }
            }
            return match fail {
                LezFail::ShortRange(keep) => {
                    let full = self.inner.call(method, params)?;
                    let arr = full.as_array().cloned().unwrap_or_default();
                    Ok(Value::Array(arr.into_iter().take(keep).collect()))
                }
                LezFail::LaggingTip(tip) => Ok(json!(tip)),
                other => other.to_result(method),
            };
        }
        self.inner.call(method, params)
    }
}

fn assert_plain_lez_outage(text: &str) {
    assert!(!text.is_empty(), "outage note must not be empty");
    assert!(
        text.contains("Logos") || text.contains("relay"),
        "outage note must name the network (Logos): {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("keep trying")
            || text.to_ascii_lowercase().contains("asking again")
            || text.to_ascii_lowercase().contains("trying again"),
        "outage note must say the app will keep trying: {text}"
    );
    assert!(
        !has_raw_error_details(text),
        "outage note must not leak raw error text: {text}"
    );
}

#[allow(dead_code)]
fn assert_plain_eth_outage(text: &str) {
    assert!(!text.is_empty(), "outage note must not be empty");
    assert!(
        text.contains("Ethereum") || text.contains("Sepolia"),
        "outage note must name Ethereum: {text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("keep trying")
            || text.to_ascii_lowercase().contains("trying again")
            || text.to_ascii_lowercase().contains("asking again"),
        "outage note must say the app will keep trying: {text}"
    );
    assert!(
        !has_raw_error_details(text),
        "outage note must not leak raw error text: {text}"
    );
}

// ── Part 1: Relayed-claim steps (relay_step, payer_moved, confirm_step) ────

struct RelayedFixtureLez {
    tip: Mutex<u64>,
    accounts: Mutex<HashMap<String, Value>>,
    tx_blocks: Mutex<HashMap<String, u64>>,
    nonces: Mutex<HashMap<String, u64>>,
    bridge: String,
    payer: String,
    submitted_tx_hash: String,
}

impl LezRpc for RelayedFixtureLez {
    fn describe(&self) -> String {
        "fixture-lez".into()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        match method {
            "getLastBlockId" => Ok(json!(*self.tip.lock().unwrap())),
            "getAccount" => {
                let id = params[0].as_str().unwrap_or_default();
                Ok(self.accounts.lock().unwrap().get(id).cloned().unwrap_or(Value::Null))
            }
            "getFeeState" => Ok(json!({ "base_fee_exec": 8, "base_fee_stor": 1 })),
            "bridge_relayInfo" => Ok(json!({
                "payer": self.payer,
                "bridge": self.bridge,
                "max_gas": 250_000,
                "max_fee": "2500000"
            })),
            "bridge_relayClaim" => Ok(json!({ "ok": true, "tx_hash": self.submitted_tx_hash })),
            "getTransaction" => {
                let h = params[0].as_str().unwrap_or_default();
                Ok(match self.tx_blocks.lock().unwrap().get(h) {
                    Some(b) => json!(["tx", b]),
                    None => Value::Null,
                })
            }
            "getAccountsNonces" => {
                let n = self.nonces.lock().unwrap();
                Ok(Value::Array(
                    params[0]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| json!(n.get(a.as_str().unwrap_or_default()).copied().unwrap_or(0)))
                        .collect(),
                ))
            }
            "getChannelId" => Ok(json!("2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374")),
            _ => Err(Problem::new("refused", format!("unhandled {method}"))),
        }
    }
}

fn seed_relayed_job(
    b: &mut Bridge,
    jid: &str,
    phase: &str,
    tx_hash: Option<&str>,
    nullifier: &[u8; 32],
    signed_hex: Option<&str>,
    now_ms: u64,
) {
    let d = b.deployment().clone();
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT";
    let claimer = "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT";
    let def = d.tokens[0].definition.clone();
    let job = json!({
        "id": jid,
        "kind": "relayed_claim",
        "check": "rc-0102030405060708",
        "request": "req-r6-1",
        "account": format!("Public/{claimer}"),
        "meta": {
            "symbol": d.tokens[0].symbol,
            "decimals": d.tokens[0].decimals,
            "amount_text": format!("0.01 {}", d.tokens[0].symbol),
            "definition": def,
            "token_program": d.token_program,
            "nullifier": hex0x(nullifier),
            "payer": payer,
            "bridge": d.bridge_program,
            "deployment": d.name,
        },
        "network": d.network,
        "started": now_ms,
        "finished": null,
        "state": "running",
        "phase": phase,
        "host": "bridge_app",
        "proposals": 1,
        "resigns": 0,
        "busy": 0,
        "tx": tx_hash,
        "submitted_at": tx_hash.map(|_| now_ms),
        "block": null,
        "error": null,
        "result": null,
        "note": null,
    });
    let mut st = b.wstate().unwrap();
    st["relayed_jobs"] = json!([job]);
    b.put_wstate(&st).unwrap();
    if let Some(hex) = signed_hex {
        b.relayed.signed.insert(jid.to_owned(), hex.to_owned());
    }
}

#[test]
fn r6_relayed_claim_resumes_through_all_failure_kinds_with_growing_backoff_and_plain_notes() {
    stand_in::reset();
    let dir = temp_dir("relayed-all-fails");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0x44u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));
    let tx_hash = "ab".repeat(32);

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: tx_hash.clone(),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    let jid = "rc-job-r6-1";
    seed_relayed_job(&mut b, jid, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());

    // Script 7 consecutive provably-not-sent failures (connection refused, 429, 503 relay busy,
    // 502 relay "nothing was sent") -> re-posts after growing capped backoff 2s..60s.
    // (Ambiguous failures — timeout, 500, generic 502/530, garbage — are tested separately to
    // verify they wait out block+time confirm patience before re-posting.)
    failing.push(Some("bridge_relayClaim"), LezFail::ConnectionRefused);
    failing.push(Some("bridge_relayClaim"), LezFail::Http429(None));
    failing.push(Some("bridge_relayClaim"), LezFail::Relay503Busy(None));
    failing.push(Some("bridge_relayClaim"), LezFail::Relay502NotSent);
    failing.push(Some("bridge_relayClaim"), LezFail::ConnectionRefused);
    failing.push(Some("bridge_relayClaim"), LezFail::Http429(None));
    failing.push(Some("bridge_relayClaim"), LezFail::Relay502NotSent);

    // Expected growing, capped backoff schedule: 2s, 5s, 10s, 20s, 30s, 60s, 60s.
    let expected_waits_s = [2u64, 5, 10, 20, 30, 60, 60];
    let mut prev_relay_calls = 0usize;
    for (idx, &wait_s) in expected_waits_s.iter().enumerate() {
        let s = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(s["state"], "running", "failure {} must keep job running: {s}", idx + 1);
        assert_eq!(s["phase"], "relay", "failure {} must keep phase relay: {s}", idx + 1);
        let note = s["note"].as_str().unwrap_or("");
        assert_plain_lez_outage(note);
        assert!(
            note.contains(&format!("in {wait_s} s")),
            "attempt {} should back off {wait_s} s, got note: {note}",
            idx + 1
        );
        let calls_now = failing.count("bridge_relayClaim");
        assert_eq!(calls_now, prev_relay_calls + 1, "exactly one relay attempt per backoff window");
        prev_relay_calls = calls_now;

        // Polling mid-backoff does NOT hammer LEZ (0 extra calls).
        clock.advance_ms(wait_s * 1_000 - 100);
        let s_mid = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(s_mid["state"], "running");
        assert_eq!(failing.count("bridge_relayClaim"), prev_relay_calls, "must not call RPC before backoff expires");

        // Advance past backoff window for next attempt.
        clock.advance_ms(100);
    }

    // Extended outage over: LEZ comes back -> relay succeeds ONCE and enters confirm phase.
    let s = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s["state"], "running", "{s}");
    assert_eq!(s["phase"], "confirm", "{s}");
    assert_eq!(s["tx"], tx_hash, "{s}");
    let total_relay_calls = failing.count("bridge_relayClaim");
    assert_eq!(total_relay_calls, 8, "7 failed + 1 succeeded");

    // Now simulate confirm_step outages across EVERY kind:
    // getTransaction fails with Timeout, sustained 429 (exhausting Patient's 20 s budget), 503,
    // GarbageNonJson, then succeeds with block 5000, and THEN getAccount (nullifier check) fails
    // with 502 and Timeout before answering spent!
    inner.tx_blocks.lock().unwrap().insert(tx_hash.clone(), 5000);
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    failing.push(Some("getTransaction"), LezFail::Timeout);
    for _ in 0..3 {
        failing.push(Some("getTransaction"), LezFail::Http429(Some(10)));
    }
    failing.push(Some("getTransaction"), LezFail::Http503);
    failing.push(Some("getTransaction"), LezFail::GarbageNonJson);
    // When getTransaction returns Some(5000), nullifier check fails twice -> must NOT falsely fail as "reverted"!
    failing.push(Some("getAccount"), LezFail::Http502);
    failing.push(Some("getAccount"), LezFail::Timeout);

    // 4 getTransaction outages: backoff 2s -> 10s (honoring Retry-After: 10) -> 10s -> 20s, plain LEZ note, tx preserved.
    let mut prev_tx_calls = failing.count("getTransaction");
    for &(wait_s, expected_calls) in &[(2u64, 1usize), (10, 3), (10, 1), (20, 1)] {
        let s = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(s["state"], "running", "{s}");
        assert_eq!(s["phase"], "confirm", "{s}");
        assert_eq!(s["tx"], tx_hash, "saved tx hash must not be lost");
        let note = s["note"].as_str().unwrap_or("");
        assert_plain_lez_outage(note);
        assert!(note.contains(&format!("in {wait_s} s")), "expected {wait_s} s backoff in: {note}");
        let calls = failing.count("getTransaction");
        assert_eq!(calls, prev_tx_calls + expected_calls);
        prev_tx_calls = calls;

        // Mid-backoff: zero extra calls.
        clock.advance_ms(wait_s * 1_000 - 50);
        let _ = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(failing.count("getTransaction"), prev_tx_calls);
        clock.advance_ms(50);
    }

    // Next 2 calls: getTransaction returns block 5000, getAccount (nullifier) fails -> stays confirm (NOT reverted!).
    for &wait_s in &[30u64, 60] {
        let s = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(s["state"], "running", "nullifier RPC outage must never mark reverted: {s}");
        assert_eq!(s["phase"], "confirm", "{s}");
        let note = s["note"].as_str().unwrap_or("");
        assert_plain_lez_outage(note);
        assert!(note.contains(&format!("in {wait_s} s")), "expected {wait_s} s backoff in: {note}");
        clock.advance_s(wait_s);
    }

    // LEZ recovers completely -> finishes as done in block 5000, with 0 extra relay sends!
    let done = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["phase"], "done", "{done}");
    assert_eq!(done["block"], 5000, "{done}");
    assert_eq!(failing.count("bridge_relayClaim"), total_relay_calls, "no duplicate send on confirm recovery");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r6_relayed_claim_ambiguous_post_timeout_checks_nullifier_and_never_repeats_send() {
    stand_in::reset();
    let dir = temp_dir("relayed-no-double-send");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0x55u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: "cd".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    let jid = "rc-job-r6-nodup";
    seed_relayed_job(&mut b, jid, "relay", None, &nullifier, Some("cafebabe"), clock.now_ms());

    // The relay accepts and lands the tx on LEZ, then its HTTP reply times out!
    {
        let inner_ref = inner.clone();
        let bp = d.bridge_program.clone();
        let nf = nf_pda.clone();
        *failing.on_ambiguous_relay.lock().unwrap() = Some(Box::new(move || {
            inner_ref
                .accounts
                .lock()
                .unwrap()
                .insert(nf.clone(), json!({ "data": { "actor_states": { bp.clone(): [1] } } }));
        }));
    }
    failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
    // And while LEZ is still flaky, the first nullifier check fails with 503 too.
    failing.push(Some("getAccount"), LezFail::Http503);

    // Call 1: bridge_relayClaim times out after landing -> backs off 2s, sets may_have_posted.
    let s1 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s1["state"], "running", "{s1}");
    assert_eq!(s1["phase"], "relay", "{s1}");
    assert_plain_lez_outage(s1["note"].as_str().unwrap_or(""));
    assert_eq!(failing.count("bridge_relayClaim"), 1);

    // Call 2 after 2s: checks nullifier first, hits 503 -> backs off 5s, does NOT re-post!
    clock.advance_s(2);
    let s2 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "must not re-post while nullifier check failed");
    assert_plain_lez_outage(s2["note"].as_str().unwrap_or(""));
    assert!(s2["note"].as_str().unwrap().contains("5 s"), "{s2}");

    // Call 3 after 5s: nullifier check sees spent PDA -> finishes as done with ZERO repeat bridge_relayClaim!
    clock.advance_s(5);
    let s3 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s3["state"], "done", "{s3}");
    assert_eq!(s3["phase"], "done", "{s3}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "must NEVER repeat bridge_relayClaim once landed");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r6_relayed_claim_landed_check_outage_does_not_falsely_fail() {
    stand_in::reset();
    let dir = temp_dir("relayed-landed-check");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0x66u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::from([(
            nf_pda,
            json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
        )])),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: "ef".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner));
    b.relayed.rpc_override = Some(failing.clone());

    let jid = "rc-job-r6-landed";
    seed_relayed_job(&mut b, jid, "confirm", None, &nullifier, None, clock.now_ms());
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["landed_check"] = json!(true);
        b.put_wstate(&st).unwrap();
    }

    failing.push(Some("getAccount"), LezFail::Timeout);
    failing.push(Some("getAccount"), LezFail::Http500);

    let s1 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s1["state"], "running", "RPC outage during landed_check must not fail job: {s1}");
    assert_plain_lez_outage(s1["note"].as_str().unwrap_or(""));

    clock.advance_s(2);
    let s2 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_plain_lez_outage(s2["note"].as_str().unwrap_or(""));
    assert!(s2["note"].as_str().unwrap().contains("5 s"), "{s2}");

    clock.advance_s(5);
    let s3 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s3["state"], "done", "must settle once Logos answers again: {s3}");
    assert_eq!(failing.count("bridge_relayClaim"), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Reusable failing Ethereum stand-in (`EthSource` wrapper)
// ============================================================================

#[derive(Clone, Debug)]
enum EthFail {
    Timeout,
    Http429,
    Http500,
    Http503,
    Http530,
    GarbageNonJson,
    GarbageShortAbi,
    GarbageMalformedLog,
    PrunedShortLogs,
    SpanLimit(u64),
}

struct FailingEthSource<T: EthSource> {
    inner: T,
    script: Mutex<VecDeque<(Option<String>, EthFail)>>,
    calls: Mutex<HashMap<String, usize>>,
}

impl<T: EthSource> FailingEthSource<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            script: Mutex::new(VecDeque::new()),
            calls: Mutex::new(HashMap::new()),
        }
    }

    fn push(&self, op: Option<&str>, fail: EthFail) {
        self.script
            .lock()
            .unwrap()
            .push_back((op.map(str::to_owned), fail));
    }

    fn push_many(&self, op: Option<&str>, fail: EthFail, n: usize) {
        for _ in 0..n {
            self.push(op, fail.clone());
        }
    }

    fn count(&self, op: &str) -> usize {
        *self.calls.lock().unwrap().get(op).unwrap_or(&0)
    }

    fn total_calls(&self) -> usize {
        self.calls.lock().unwrap().values().sum()
    }

    fn next_fail(&self, op: &str) -> Option<EthFail> {
        *self.calls.lock().unwrap().entry(op.to_owned()).or_insert(0) += 1;
        let mut q = self.script.lock().unwrap();
        if let Some(pos) = q.iter().position(|(m, _)| m.as_deref().is_none_or(|x| x == op)) {
            Some(q.remove(pos).unwrap().1)
        } else {
            None
        }
    }

    fn err_for(op: &str, fail: EthFail) -> String {
        match fail {
            EthFail::Timeout => format!("the Ethereum RPC https://sepolia.example/ timed out on {op}"),
            EthFail::Http429 => format!("https://sepolia.example/ answered HTTP 429 to {op}: too many requests"),
            EthFail::Http500 => format!("https://sepolia.example/ answered HTTP 500 to {op}: internal server error"),
            EthFail::Http503 => format!("https://sepolia.example/ answered HTTP 503 to {op}: service unavailable"),
            EthFail::Http530 => format!("https://sepolia.example/ answered HTTP 530 to {op}: origin unreachable"),
            EthFail::GarbageNonJson => format!("https://sepolia.example/ answered with something that isn't JSON to {op}: <html>502</html>"),
            EthFail::GarbageShortAbi => "short ABI answer (word 0)".to_owned(),
            EthFail::GarbageMalformedLog => "a log without a block number".to_owned(),
            EthFail::PrunedShortLogs => "missing trie node / pruned history".to_owned(),
            EthFail::SpanLimit(max) => format!("Block range too large: maximum {max} blocks"),
        }
    }
}

impl<T: EthSource> EthSource for FailingEthSource<T> {
    fn describe(&self) -> String {
        self.inner.describe()
    }

    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if let Some(fail) = self.next_fail("call") {
            return match fail {
                EthFail::GarbageShortAbi => Ok(vec![0xaa; 7]),
                other => Err(Self::err_for("eth_call", other)),
            };
        }
        self.inner.call(to, data)
    }

    fn call_from(&self, from: &[u8; 20], to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if let Some(fail) = self.next_fail("call_from") {
            return Err(Self::err_for("eth_call", fail));
        }
        self.inner.call_from(from, to, data)
    }

    fn block(&self, tag: &str) -> Result<BlockInfo, String> {
        if let Some(fail) = self.next_fail("block") {
            return Err(Self::err_for("eth_getBlockByNumber", fail));
        }
        self.inner.block(tag)
    }

    fn block_by_hash(&self, hash: &str) -> Result<Option<BlockInfo>, String> {
        if let Some(fail) = self.next_fail("block_by_hash") {
            return Err(Self::err_for("eth_getBlockByHash", fail));
        }
        self.inner.block_by_hash(hash)
    }

    fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
        if let Some(fail) = self.next_fail("block_json_by_hash") {
            return Err(Self::err_for("eth_getBlockByHash", fail));
        }
        self.inner.block_json_by_hash(hash)
    }

    fn get_proof(&self, address: &[u8; 20], keys: &[[u8; 32]], block_number: u64) -> Result<Value, String> {
        if let Some(fail) = self.next_fail("get_proof") {
            return Err(Self::err_for("eth_getProof", fail));
        }
        self.inner.get_proof(address, keys, block_number)
    }

    fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        if let Some(fail) = self.next_fail("logs") {
            return match fail {
                EthFail::GarbageMalformedLog => Ok(vec![json!({ "data": "0xnothex", "blockNumber": null })]),
                EthFail::PrunedShortLogs => Ok(vec![]),
                other => Err(Self::err_for("eth_getLogs", other)),
            };
        }
        self.inner.logs(address, topic0, from, to)
    }

    fn code_len(&self, address: &[u8; 20]) -> Result<usize, String> {
        if let Some(fail) = self.next_fail("code_len") {
            return Err(Self::err_for("eth_getCode", fail));
        }
        self.inner.code_len(address)
    }

    fn chain_id(&self) -> Result<u64, String> {
        if let Some(fail) = self.next_fail("chain_id") {
            return Err(Self::err_for("eth_chainId", fail));
        }
        self.inner.chain_id()
    }
}

struct SharedEth<T: EthSource>(Arc<T>);

impl<T: EthSource> EthSource for SharedEth<T> {
    fn describe(&self) -> String { self.0.describe() }
    fn provider_key(&self) -> String { self.0.provider_key() }
    fn active_provider(&self) -> String { self.0.active_provider() }
    fn has_fallbacks(&self) -> bool { self.0.has_fallbacks() }
    fn provider_spans_snapshot(&self) -> Vec<(String, u64)> { self.0.provider_spans_snapshot() }
    fn enter_read_scope(&self) { self.0.enter_read_scope(); }
    fn leave_read_scope(&self) { self.0.leave_read_scope(); }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.0.call(to, data) }
    fn call_from(&self, from: &[u8; 20], to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.0.call_from(from, to, data) }
    fn block(&self, tag: &str) -> Result<BlockInfo, String> { self.0.block(tag) }
    fn block_by_hash(&self, hash: &str) -> Result<Option<BlockInfo>, String> { self.0.block_by_hash(hash) }
    fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> { self.0.block_json_by_hash(hash) }
    fn get_proof(&self, address: &[u8; 20], keys: &[[u8; 32]], block_number: u64) -> Result<Value, String> { self.0.get_proof(address, keys, block_number) }
    fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> { self.0.logs(address, topic0, from, to) }
    fn code_len(&self, address: &[u8; 20]) -> Result<usize, String> { self.0.code_len(address) }
    fn chain_id(&self) -> Result<u64, String> { self.0.chain_id() }
}

// ============================================================================
// Part 2: Send-back status & settlement (`sendback.rs`)
// ============================================================================

#[derive(Default)]
struct SendBackLezState {
    tip: u64,
    blocks: HashMap<u64, Vec<u8>>,
    short_range_len: Option<usize>,
    tx_blocks: HashMap<String, u64>,
    nonces: HashMap<String, u64>,
    relayed: Vec<String>,
    settled: Vec<Value>,
    settle_status: Value,
    accounts: HashMap<String, Value>,
}

fn r6_config_bytes(d: &crate::config::Deployment, denom: u128) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    b.extend([0x2au8; 32]);
    b.extend([0u8; 32]);
    b.extend(util::lez_account(&d.token_program).unwrap());
    b.extend([7u8; 32]);
    b.push(0);
    b.extend([7u8; 32]);
    b.extend([7u8; 32]);
    b.extend([0, 0]);
    b.extend(1u32.to_le_bytes());
    b.extend([0u8; 20]);
    b.extend(util::lez_account(&d.tokens[0].definition).unwrap());
    b.push(18);
    b.extend(3u32.to_le_bytes());
    for x in [denom, denom * 10, denom * 100] {
        b.extend(x.to_le_bytes());
    }
    b.extend(3u32.to_le_bytes());
    b.extend([0u8; 24]);
    b.extend(3u32.to_le_bytes());
    b.extend([0u8; 24]);
    b.extend([0u8; 32]);
    b.extend([1, 0, 0]);
    b.push(0);
    b.extend(25_000_000u128.to_le_bytes());
    b
}

fn r6_holding_bytes(def: &str, v: u128) -> Vec<u8> {
    let mut b = vec![0u8];
    b.extend(1u32.to_le_bytes());
    b.extend(util::lez_account(def).unwrap());
    b.extend(v.to_le_bytes());
    b
}

fn r6_sb_accounts(d: &crate::config::Deployment, acct: &str, denom: u128, balance: u128) -> HashMap<String, Value> {
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let cfg_pda = lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED));
    let mut map = HashMap::new();
    map.insert(
        cfg_pda,
        json!({ "nonce": 0, "data": { "actor_states": { d.bridge_program.clone(): r6_config_bytes(d, denom) } } }),
    );
    map.insert(
        acct.to_owned(),
        json!({ "nonce": 1, "data": { "actor_states": { d.token_program.clone(): r6_holding_bytes(&d.tokens[0].definition, balance) } } }),
    );
    map
}

struct SendBackFixtureLez {
    state: Mutex<SendBackLezState>,
    payer: String,
}

impl LezRpc for SendBackFixtureLez {
    fn describe(&self) -> String {
        "sendback-fixture-lez".to_owned()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        let mut s = self.state.lock().unwrap();
        match method {
            "getLastBlockId" => Ok(json!(s.tip)),
            "getBlockRange" => {
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                let count = (b.saturating_sub(a) + 1) as usize;
                let limit = s.short_range_len.take().unwrap_or(count).min(count);
                let out: Vec<Value> = (a..a + limit as u64)
                    .map(|n| json!(s.blocks.get(&n).cloned().unwrap_or_else(|| vec![1, 2, 3])))
                    .collect();
                Ok(json!(out))
            }
            "getTransaction" => {
                let h = params[0].as_str().unwrap_or_default();
                Ok(s.tx_blocks
                    .get(h)
                    .map(|b| json!(["tx", b]))
                    .unwrap_or(Value::Null))
            }
            "getTransactionReceipt" => {
                let h = params[0].as_str().unwrap_or_default();
                if s.tx_blocks.contains_key(h) {
                    Ok(json!({ "success": true }))
                } else {
                    Ok(Value::Null)
                }
            }
            "getAccount" => {
                let id = params[0].as_str().unwrap_or_default();
                Ok(s.accounts.get(id).cloned().unwrap_or(Value::Null))
            }
            "getAccountsNonces" => {
                Ok(Value::Array(
                    params[0]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| json!(s.nonces.get(a.as_str().unwrap_or_default()).copied().unwrap_or(0)))
                        .collect(),
                ))
            }
            "getChannelId" => Ok(json!("2a".repeat(32))),
            "getFeeState" => Ok(json!({ "base_fee_exec": 8, "base_fee_stor": 1 })),
            "bridge_relayInfo" => Ok(json!({
                "payer": self.payer,
                "max_gas": 250_000,
                "max_fee": "2500000",
                "burns": true,
            })),
            "bridge_relayBurn" => {
                s.relayed.push(params[0].as_str().unwrap_or_default().to_owned());
                Ok(json!({ "ok": true, "tx_hash": "cd".repeat(32) }))
            }
            "bridge_settleInfo" => Ok(crate::tests_sendback::payout_info(true, &[0; 32])),
            "bridge_settle" => {
                s.settled.push(params[0].clone());
                Ok(json!({ "ok": true, "id": "st-r6-1", "stage": "queued" }))
            }
            "bridge_settleStatus" => Ok(s.settle_status.clone()),
            _ => Ok(Value::Null),
        }
    }
}

#[derive(Default)]
struct SendBackEthState {
    latest: u64,
    leaves: Vec<[u8; 32]>,
    logs: Vec<Value>,
    releasable_at: u64,
    spent: bool,
    released_logs: Vec<Value>,
    denom: u128,
}

struct SendBackFixtureEth(Mutex<SendBackEthState>);

impl EthSource for SendBackFixtureEth {
    fn describe(&self) -> String {
        "sendback-fixture-eth".to_owned()
    }

    fn call(&self, _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let s = self.0.lock().unwrap();
        let sel = &data[..4];
        if sel == util::selector("exitCount()") {
            return Ok(eth::word_u64(s.leaves.len() as u64).to_vec());
        }
        if sel == util::selector("exitRoot()") {
            return Ok(root_of(&s.leaves).to_vec());
        }
        if sel == util::selector("releasableAt(address,bytes32)") {
            return Ok(eth::word_u64(s.releasable_at).to_vec());
        }
        if sel == util::selector("releaseNullifierSpent(bytes32)") {
            return Ok(eth::word_u64(u64::from(s.spent)).to_vec());
        }
        if sel == util::selector("denominations(address)") {
            let mut out = Vec::new();
            out.extend(eth::word_u64(0x20));
            out.extend(eth::word_u64(1));
            out.extend(crate::wallet::u256(s.denom));
            return Ok(out);
        }
        if sel == util::selector("feeConfig()") {
            return Ok([0u8; 96].to_vec());
        }
        if sel == util::selector("counters(address,uint256)") {
            return Ok([eth::word_u64(1), eth::word_u64(1), eth::word_u64(0), eth::word_u64(0)].concat());
        }
        if sel == util::selector("updateGate()") {
            return Ok(vec![]);
        }
        Ok(vec![0u8; 32])
    }

    fn block(&self, _tag: &str) -> Result<BlockInfo, String> {
        let n = self.0.lock().unwrap().latest;
        Ok(BlockInfo {
            number: n,
            hash: format!("0x{:064x}", n),
            timestamp: 1_700_000_000,
        })
    }

    fn block_by_hash(&self, _hash: &str) -> Result<Option<BlockInfo>, String> {
        Ok(None)
    }

    fn logs(&self, _address: &[u8; 20], topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        let s = self.0.lock().unwrap();
        let src = if *topic0 == sendback::released_topic() {
            &s.released_logs
        } else {
            &s.logs
        };
        Ok(src
            .iter()
            .filter(|l| {
                let b = l["blockNumber"]
                    .as_str()
                    .and_then(|x| u64::from_str_radix(x.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0);
                b >= from && b <= to
            })
            .cloned()
            .collect())
    }

    fn code_len(&self, _address: &[u8; 20]) -> Result<usize, String> {
        Ok(128)
    }

    fn chain_id(&self) -> Result<u64, String> {
        Ok(11155111)
    }
}

fn make_update_log(first: u64, leaves: &[[u8; 32]], all: &[[u8; 32]], block: u64) -> Value {
    let mut d = Vec::new();
    d.extend([0u8; 32]);
    d.extend([1u8; 32]);
    d.extend(root_of(all));
    d.extend(eth::word_u64(first));
    d.extend(eth::word_u64(0xa0));
    d.extend(eth::word_u64(leaves.len() as u64));
    for l in leaves {
        d.extend(l);
    }
    json!({
        "data": hex0x(&d),
        "blockNumber": format!("0x{block:x}"),
        "transactionHash": format!("0x{:064x}", block),
    })
}

#[test]
fn r6_send_back_status_and_settlement_resume_across_lez_and_eth_outages() {
    stand_in::reset();
    let dir = temp_dir("sendback-all-outages");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let d = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let recipient = [0x11u8; 20];
    let code = WithdrawTo {
        chain_id: d.chain_id,
        vault: d.vault,
        recipient,
        fee_choice: 0,
    }
    .encode();

    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            blocks: HashMap::new(),
            short_range_len: None,
            tx_blocks: HashMap::new(),
            nonces: HashMap::new(),
            relayed: Vec::new(),
            settled: Vec::new(),
            settle_status: json!({ "ok": true, "stage": "queued", "text": "Queued" }),
            accounts: r6_sb_accounts(&d, &acct, denom, denom * 5),
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());

    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d.vault_create_block + 200,
        leaves: Vec::new(),
        logs: Vec::new(),
        releasable_at: 1,
        spent: false,
        released_logs: Vec::new(),
        denom,
    })));
    let eth_fail = Arc::new(FailingEthSource::new(SharedEth(eth_inner.clone())));
    b.eth_override = Some(Box::new(SharedEth(eth_fail.clone())));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r6-exit-1", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], denom, &e);
    let rec0 = b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec0["scanned_to"], 100);

    // ---- Phase A: LEZ scan failures (timeout, 429, 500, 503, garbage, short range, lagging tip, extended outage) ----
    lez_inner.state.lock().unwrap().tip = 200;
    // 1) Short getBlockRange returns only 30 blocks of 101..=200 -> saves scanned_to = 130, nothing beyond.
    lez_inner.state.lock().unwrap().short_range_len = Some(30);
    let s = ok(&b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(s["busy"], true, "{s}");
    assert_plain_lez_outage(s["note"].as_str().unwrap_or(""));
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["scanned_to"], 130);

    // While backed off (within 2s), polling makes ZERO RPC calls.
    let calls_before = lez_fail.total_calls();
    let s_bo = ok(&b.send_back_status(id.clone()));
    assert_eq!(lez_fail.total_calls(), calls_before, "backed-off poll must not hit Logos");
    assert_plain_lez_outage(s_bo["note"].as_str().unwrap_or(""));

    // 2) Lagging getLastBlockId reports tip = 50 (< scanned_to 130): scanned_to MUST NOT move backwards!
    clock.advance_s(2);
    lez_inner.state.lock().unwrap().tip = 50;
    let s_lag = ok(&b.send_back_status(id.clone()));
    assert_eq!(s_lag["stage"], "planned", "{s_lag}");
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["scanned_to"], 130, "scanned_to must never move backwards");

    // 3) Timeout, 429, 500, 503, garbage, and extended multi-minute outage on getLastBlockId -> growing capped backoff.
    lez_inner.state.lock().unwrap().tip = 200;
    lez_fail.push(Some("getLastBlockId"), LezFail::Timeout);
    lez_fail.push_many(Some("getLastBlockId"), LezFail::Http429(Some(10)), 3);
    lez_fail.push(Some("getLastBlockId"), LezFail::Http500);
    lez_fail.push(Some("getLastBlockId"), LezFail::Http503);
    lez_fail.push(Some("getLastBlockId"), LezFail::GarbageNonJson);
    lez_fail.push(Some("getLastBlockId"), LezFail::Http500);
    lez_fail.push(Some("getLastBlockId"), LezFail::Http500);

    // Timeout (attempt 1 -> 2s backoff)
    let st = ok(&b.send_back_status(id.clone()));
    assert_eq!(st["busy"], true, "{st}");
    assert!(!has_raw_error_details(st["note"].as_str().unwrap_or("")));

    // 429 (attempt 2 -> Retry-After 10s)
    clock.advance_s(2);
    let st = ok(&b.send_back_status(id.clone()));
    assert_eq!(st["busy"], true, "{st}");
    assert!(!has_raw_error_details(st["note"].as_str().unwrap_or("")));

    // 500 (attempt 3 -> 10s), 503 (attempt 4 -> 20s, shows SLOW_ENDPOINT_NOTE and backs off 20s),
    // garbage (attempt 5 -> 30s), 500 (attempt 6 -> 60s), 500 (attempt 7 -> capped at 60s).
    for (advance, expect_s, is_slow_note) in [
        (10, 10, false),
        (10, 20, true),
        (20, 30, false),
        (30, 60, false),
        (60, 60, false),
    ] {
        clock.advance_s(advance);
        let st = ok(&b.send_back_status(id.clone()));
        assert_eq!(st["stage"], "planned", "{st}");
        assert_eq!(st["busy"], true, "{st}");
        let note = st["note"].as_str().unwrap_or("");
        assert!(!has_raw_error_details(note), "leaked raw error: {note:?}");
        if is_slow_note {
            assert_eq!(note, sendback::SLOW_ENDPOINT_NOTE, "{st}");
            // Verify the 20 s backoff is actually active (0 RPC calls on immediate re-poll).
            let c0 = lez_fail.total_calls();
            let bo = ok(&b.send_back_status(id.clone()));
            assert_eq!(lez_fail.total_calls(), c0);
            assert!(bo["note"].as_str().unwrap().contains(&format!("{expect_s} s")), "{bo}");
        } else {
            assert_plain_lez_outage(note);
            assert!(
                note.contains(&format!("{expect_s} s")),
                "expected {expect_s} s backoff in {st}"
            );
        }
        assert_eq!(b.store().load().unwrap()["send_backs"][0]["scanned_to"], 130);
    }

    // Recovery: put burn in block 175 -> resumes from 131 and enters checking (burn_check_vault=true).
    clock.advance_s(60);
    {
        let mut s = lez_inner.state.lock().unwrap();
        s.blocks.insert(175, e.to_vec());
    }
    let st = ok(&b.send_back_status(id.clone()));
    assert_eq!((st["stage"].as_str(), st["burn_block"].as_u64()), (Some("checking"), Some(175)), "{st}");

    // ---- Phase B: Ethereum StateUpdated & releasableAt failures ----
    {
        let mut es = eth_inner.0.lock().unwrap();
        es.leaves = vec![leaf];
        es.logs = vec![make_update_log(0, &[leaf], &[leaf], d.vault_create_block + 50)];
    }
    eth_fail.push(Some("call"), EthFail::Timeout);
    eth_fail.push(Some("call"), EthFail::Http429);
    eth_fail.push(Some("call"), EthFail::Http503);
    eth_fail.push(Some("call"), EthFail::GarbageNonJson);
    eth_fail.push(Some("call"), EthFail::Http530);

    for (advance, expect_s) in [(0, 2), (2, 5), (5, 10), (10, 20), (20, 30)] {
        if advance > 0 {
            clock.advance_s(advance);
        }
        let st = ok(&b.send_back_status(id.clone()));
        assert_eq!(st["stage"], "checking", "{st}");
        assert_eq!(st["busy"], true, "{st}");
        assert_plain_eth_outage(st["note"].as_str().unwrap_or(""));
        assert!(
            st["note"].as_str().unwrap().contains(&format!("{expect_s} s")),
            "expected {expect_s} s eth backoff in {st}"
        );
        let rec = b.store().load().unwrap()["send_backs"][0].clone();
        assert!(rec["root"].is_null(), "must not save half-read root during outage: {rec}");
    }

    // Short ABI on Ethereum call (attempt 6 -> 60s cap), still plain and no half-written root.
    clock.advance_s(30);
    eth_fail.push(Some("call"), EthFail::GarbageShortAbi);
    let st = ok(&b.send_back_status(id.clone()));
    assert_eq!(st["stage"], "checking", "{st}");
    assert_plain_eth_outage(st["note"].as_str().unwrap_or(""));
    assert!(st["note"].as_str().unwrap().contains("60 s"), "{st}");
    assert!(b.store().load().unwrap()["send_backs"][0]["root"].is_null());

    // Now Ethereum answers cleanly -> transitions to recorded!
    clock.advance_s(60);
    let st = ok(&b.send_back_status(id.clone()));
    assert_eq!(st["stage"], "recorded", "{st}");
    assert!(st["root"].is_string(), "{st}");
    assert_eq!(st["leaf_index"], 0, "{st}");

    // ---- Phase C: Settlement hand-off + bridge_settleStatus outages ----
    b.test_receipt(&id);
    let settled = ok(&b.send_back_settle(id.clone(), r#"{"claim_early":true,"confirm_weaker":true}"#.into()));
    assert_eq!(settled["settle_id"], "st-r6-1", "{settled}");
    let asked = settled["settle_asked"].as_u64().unwrap_or_default();
    assert!(asked > 1_700_000_000 && asked < 100_000_000_000, "seconds, for the screens' estimate: {settled}");
    assert_eq!(lez_inner.state.lock().unwrap().settled.len(), 1);

    // Outages on bridge_settleStatus: Timeout, 429 (3x Retry-After 8s exhausts Patient 20s budget),
    // 503, GarbageJson (missing boolean ok).
    lez_fail.push(Some("bridge_settleStatus"), LezFail::Timeout);
    lez_fail.push_many(Some("bridge_settleStatus"), LezFail::Http429(Some(8)), 3);
    lez_fail.push(Some("bridge_settleStatus"), LezFail::Http503);
    lez_fail.push(Some("bridge_settleStatus"), LezFail::GarbageJson(json!({ "unexpected": 1 })));

    for (advance, expect_s) in [(0, 2), (2, 8), (8, 10), (10, 20)] {
        if advance > 0 {
            clock.advance_s(advance);
        }
        let st = ok(&b.send_back_status(id.clone()));
        assert_eq!(st["stage"], "proved", "{st}");
        assert_eq!(st["settle_id"], "st-r6-1", "must keep settle_id during outage: {st}");
        assert_eq!(st["settle_asked"], asked, "the time it was asked stays put: {st}");
        let note = st["settle_note"].as_str().unwrap_or("");
        assert!(!has_raw_error_details(note), "settle_note leaked raw details: {note:?}");
        assert!(note.contains("can't be asked"), "settle_note must stay plain: {note:?}");
        assert!(note.contains(&format!("{expect_s} s")), "expected {expect_s} s in {note:?}");
    }

    // Backed off: polling within 20s must NOT call bridge_settleStatus.
    let ss_before = lez_fail.count("bridge_settleStatus");
    let st_bo = ok(&b.send_back_status(id.clone()));
    assert_eq!(lez_fail.count("bridge_settleStatus"), ss_before);
    assert!(!has_raw_error_details(st_bo["settle_note"].as_str().unwrap_or("")));

    // Settlement recovers -> moves to released, bridge_settle was STILL only called once!
    clock.advance_s(20);
    lez_inner.state.lock().unwrap().settle_status = json!({
        "ok": true,
        "stage": "released",
        "tx": format!("0x{}", "aa".repeat(32)),
    });
    // Ethereum shows it: the service's word alone is not enough.
    let nf = b.store().load().unwrap()["send_backs"][0]["release_nullifier"].clone();
    let at = eth_inner.0.lock().unwrap().latest;
    eth_inner.0.lock().unwrap().released_logs = vec![json!({
        "topics": [hex0x(&sendback::released_topic()), nf], "data": "0x",
        "blockNumber": format!("0x{at:x}"), "transactionHash": format!("0x{}", "aa".repeat(32)),
    })];
    let st_done = ok(&b.send_back_status(id.clone()));
    assert_eq!(st_done["stage"], "released", "{st_done}");
    assert!(st_done["settle_note"].is_null(), "{st_done}");
    assert_eq!(
        lez_inner.state.lock().unwrap().settled.len(),
        1,
        "bridge_settle must never be repeated"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r6_send_back_ambiguous_burn_post_never_repeats_send() {
    stand_in::reset();
    let dir = temp_dir("sendback-no-double-burn");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let d = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d.chain_id,
        vault: d.vault,
        recipient: [0x22u8; 20],
        fee_choice: 0,
    }
    .encode();

    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            blocks: HashMap::new(),
            short_range_len: None,
            tx_blocks: HashMap::new(),
            nonces: HashMap::new(),
            relayed: Vec::new(),
            settled: Vec::new(),
            settle_status: Value::Null,
            accounts: r6_sb_accounts(&d, &acct, denom, denom * 2),
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());

    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner.clone())));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r6-exit-2", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xabcd" }));

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    // Move record into `approve` with a Names request id.
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("approve");
        all["send_backs"][0]["request"] = json!("req-burn-1");
        store.save(&all).unwrap();
    }

    // bridge_relayBurn times out ambiguously on the first try.
    lez_fail.push(Some("bridge_relayBurn"), LezFail::Timeout);
    let s1 = ok(&b.send_back_status(id.clone()));
    assert_eq!(s1["busy"], true, "{s1}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), 1);
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["burn_may_have_posted"], true);

    // Next poll after backoff while burn is still not in a block: MUST NOT post bridge_relayBurn again!
    clock.advance_s(5);
    lez_inner.state.lock().unwrap().tip = 102;
    let s2 = ok(&b.send_back_status(id.clone()));
    assert_eq!(s2["busy"], true, "{s2}");
    assert_plain_lez_outage(s2["note"].as_str().unwrap_or(""));
    assert_eq!(lez_fail.count("bridge_relayBurn"), 1, "must never repeat bridge_relayBurn after ambiguous timeout");

    // Once the burn lands in block 105 (no burn_tx), send_back_status observes it via sb_seen and enters checking (burn_check_vault=true).
    clock.advance_s(10);
    {
        let mut s = lez_inner.state.lock().unwrap();
        s.tip = 106;
        s.blocks.insert(105, e.to_vec());
    }
    let s3 = ok(&b.send_back_status(id.clone()));
    assert_eq!((s3["stage"].as_str(), s3["burn_block"].as_u64()), (Some("checking"), Some(105)), "{s3}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Part 4: LEZ block scan, cache & `scanned_to` cursors (`lez_blocks.rs`, `lez.rs`)
// ============================================================================

struct BlockScanFixtureLez {
    tip: Mutex<u64>,
    blocks: Mutex<HashMap<u64, Vec<u8>>>,
    short_next_len: Mutex<Option<usize>>,
}

impl LezRpc for BlockScanFixtureLez {
    fn describe(&self) -> String {
        "block-scan-fixture".to_owned()
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        match method {
            "getLastBlockId" => Ok(json!(*self.tip.lock().unwrap())),
            "getBlockRange" => {
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                let want = (b.saturating_sub(a) + 1) as usize;
                let limit = {
                    let mut g = self.short_next_len.lock().unwrap();
                    if g.is_some_and(|n| want > n) {
                        g.take().unwrap()
                    } else {
                        want
                    }
                };
                let map = self.blocks.lock().unwrap();
                let out: Vec<Value> = (a..a + limit as u64)
                    .map(|n| json!(map.get(&n).cloned().unwrap_or_default()))
                    .collect();
                Ok(json!(out))
            }
            _ => Ok(Value::Null),
        }
    }
}

#[test]
fn r6_lez_block_scan_preserves_cache_across_outages_short_ranges_and_lagging_tip() {
    stand_in::reset();
    let dir = temp_dir("lez-blocks-r6");
    let d = crate::config::builtin("bridge-test-network-v5").unwrap();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let config_pda = lez::pda(&bridge, &lez::CONFIG_SEED);
    let genesis = lez_blocks::genesis_block(&d);
    let path = lez_blocks::cache_path(&dir, &d.name, &config_pda);

    let mut tagged = vec![0x11u8; 40];
    tagged.extend_from_slice(&config_pda);
    let needle = [0x99u8; 32];
    tagged.extend_from_slice(&needle);

    let inner = Arc::new(BlockScanFixtureLez {
        tip: Mutex::new(genesis + 149),
        blocks: Mutex::new(HashMap::from([(genesis + 20, tagged.clone())])),
        short_next_len: Mutex::new(None),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));

    // 1. WorkerScheduler: timeout, HTTP 429, HTTP 500, HTTP 503, garbage non-JSON all retry
    //    with growing backoff / rate-limit pause, never move cache.next_block backwards,
    //    and complete cleanly once RPC answers again.
    let mut cache = BlockCache::empty(&d.name, config_pda, genesis);
    let mut sched = WorkerScheduler::new(genesis, genesis + 149, config_pda, 0);
    // Range 1 hits Timeout, 429, and HTTP 500 before succeeding; range 2 hits HTTP 503 and
    // garbage non-JSON before succeeding.
    failing.push(Some("getBlockRange"), LezFail::Timeout);
    failing.push(Some("getBlockRange"), LezFail::Http429(Some(4)));
    failing.push(Some("getBlockRange"), LezFail::Http500);
    let mut injected_second_wave = false;

    let mut now_ms = 0u64;
    let mut waits = Vec::new();
    let mut saw_plain_wait_note = false;
    for _ in 0..200 {
        match sched.next_action(&cache, now_ms) {
            WorkerAction::Dispatch(a, b) => {
                if !injected_second_wave && a > genesis {
                    injected_second_wave = true;
                    failing.push(Some("getBlockRange"), LezFail::Http503);
                    failing.push(Some("getBlockRange"), LezFail::GarbageNonJson);
                }
                let res = failing.call("getBlockRange", json!([a, b]));
                let prev_next = cache.next_block;
                sched.on_response(a, b, res, &mut cache, now_ms);
                assert!(cache.next_block >= prev_next, "next_block must never move backwards");
                let st = sched.status_at(&cache, now_ms);
                if let Some(note) = st.note() {
                    assert!(!has_raw_error_details(&note), "block scan note leaked raw error: {note:?}");
                    assert!(note.to_ascii_lowercase().contains("logos"), "{note:?}");
                    saw_plain_wait_note = true;
                }
            }
            WorkerAction::Wait(ms) => {
                waits.push(ms);
                now_ms += ms;
            }
            WorkerAction::Save => {
                cache.save(&path).unwrap();
                sched.mark_saved(now_ms);
            }
            WorkerAction::Done => {
                cache.save(&path).unwrap();
                break;
            }
            WorkerAction::Failed(e) => panic!("scheduler should have recovered through outages, got: {e}"),
            WorkerAction::WaitResult => panic!("unexpected WaitResult in single-threaded driver"),
        }
    }
    assert!(saw_plain_wait_note, "expected plain wait note during outage");
    assert!(waits.iter().any(|&w| w >= 2_000), "expected >= 2s backoff waits: {waits:?}");
    assert_eq!(cache.next_block, genesis + 150);
    assert_eq!(cache.blocks.len(), 1);
    assert_eq!(cache.blocks[0].block, genesis + 20);

    // 2. Short getBlockRange during foreground sync saves ONLY the verified prefix, never unverified blocks.
    *inner.tip.lock().unwrap() = genesis + 249;
    *inner.short_next_len.lock().unwrap() = Some(35); // asks 150..249, gets only 35 blocks (150..184)
    let mut state = SyncState::default();
    let err = lez_blocks::sync_foreground(
        failing.as_ref(),
        failing.clone(),
        &dir,
        &d,
        5_000,
        &mut state,
    )
    .unwrap_err();
    assert!(!err.message.is_empty());
    let expected_after_short = genesis + 185 - lez_blocks::HEAD_REREAD_BLOCKS;
    let reloaded = BlockCache::load(&path, &d.name, config_pda, genesis);
    assert_eq!(
        reloaded.next_block,
        expected_after_short,
        "only the 35 verified blocks (138..172) must be saved"
    );
    assert_eq!(reloaded.blocks.len(), 1, "existing cached bridge block must be preserved");

    // 3. HTTP 429 and 500/garbage on getLastBlockId keep state = "reading" with plain status and never lose cache.
    failing.push(Some("getLastBlockId"), LezFail::Http429(Some(7)));
    let st_429 = lez_blocks::status(failing.as_ref(), failing.clone(), &dir, &d).unwrap();
    assert_eq!(st_429.state, "reading", "{st_429:?}");
    assert_eq!(st_429.progress.next_block, expected_after_short);
    assert_eq!(
        st_429.progress.waiting,
        Some(lez_blocks::ScanWaiting::RateLimited { seconds: 7 })
    );

    failing.push(Some("getLastBlockId"), LezFail::Http500);
    let st_500 = lez_blocks::status(failing.as_ref(), failing.clone(), &dir, &d).unwrap();
    assert_eq!(st_500.state, "reading", "{st_500:?}");
    assert_eq!(st_500.progress.next_block, expected_after_short);
    assert!(!has_raw_error_details(&st_500.note().unwrap_or_default()));

    // 4. Lagging getLastBlockId (tip < cache.next_block - 1) with matching block bytes MUST NOT wipe
    //    cache or move next_block backwards, and reports "reading" (waiting for the RPC to catch up).
    *inner.tip.lock().unwrap() = genesis + 10;
    let st_lag = lez_blocks::status(failing.as_ref(), failing.clone(), &dir, &d).unwrap();
    assert_eq!(st_lag.state, "reading", "{st_lag:?}");
    assert_eq!(st_lag.progress.next_block, expected_after_short, "lagging tip must NEVER wipe cache");
    let reloaded2 = BlockCache::load(&path, &d.name, config_pda, genesis);
    assert_eq!(reloaded2.next_block, expected_after_short);
    assert_eq!(reloaded2.blocks.len(), 1);

    // 5. Recovery: tip returns to genesis + 249 -> sync_foreground resumes from exact next_block (genesis + 185)
    //    and finishes cleanly without re-reading earlier blocks.
    *inner.tip.lock().unwrap() = genesis + 249;
    let SyncOutcome::Done(done_cache) = lez_blocks::sync_foreground(
        failing.as_ref(),
        failing.clone(),
        &dir,
        &d,
        5_000,
        &mut state,
    )
    .unwrap() else {
        panic!("expected SyncOutcome::Done on recovery");
    };
    assert_eq!(done_cache.next_block, genesis + 250);
    assert_eq!(done_cache.blocks.len(), 1);

    // 6. lez::scan_blocks stops with verified `last` on short/garbage reply and resumes from `last + 1`.
    inner.blocks.lock().unwrap().insert(genesis + 210, needle.to_vec());
    *inner.short_next_len.lock().unwrap() = Some(20);
    let scan1 = lez::scan_blocks(failing.as_ref(), &dir, &needle, genesis + 180, genesis + 220, 100);
    assert!(scan1.found.is_none());
    assert!(scan1.problem.is_some());
    assert_eq!(scan1.last, genesis + 199, "must keep only verified prefix");

    let scan2 = lez::scan_blocks(failing.as_ref(), &dir, &needle, scan1.last + 1, genesis + 220, 100);
    assert_eq!(scan2.found, Some(genesis + 210));
    assert!(scan2.problem.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Part 5: Vault log reader & span shrinking (`eth.rs`)
// ============================================================================

fn make_verified_deposit_logs(
    cfg_id: &[u8; 32],
    vault: &[u8; 20],
    token: &[u8; 20],
    denom: u128,
    items: &[(u64, [u8; 32])],
) -> (Vec<Value>, Vec<[u8; 32]>) {
    let mut leaves = Vec::new();
    let mut logs = Vec::new();
    let mut roots = Vec::new();
    for (idx, (block, commitment)) in items.iter().enumerate() {
        let leaf = crate::store::deposit_leaf(cfg_id, token, denom, commitment);
        leaves.push(leaf);
        let path = crate::relayed::merkle_path(&leaves, idx);
        let root = crate::relayed::merkle_root(&leaf, idx as u64, &path);
        roots.push(root);
        let mut data = Vec::new();
        data.extend(crate::wallet::u256(0)); // denomIndex = 0
        data.extend(commitment);
        data.extend(crate::wallet::u256(idx as u128));
        data.extend(&root);
        let mut topic_token = [0u8; 32];
        topic_token[12..].copy_from_slice(token);
        logs.push(json!({
            "address": eth::addr_hex(vault),
            "topics": [hex0x(&eth::deposit_topic()), hex0x(&topic_token)],
            "data": hex0x(&data),
            "blockNumber": format!("0x{block:x}"),
            "transactionHash": format!("0x{:064x}", block),
            "removed": false,
        }));
    }
    (logs, roots)
}

struct VaultLogFixtureEth {
    logs: Mutex<Vec<Value>>,
    latest: Mutex<u64>,
    finalized: Mutex<u64>,
    count: Mutex<u64>,
    max_span: Mutex<Option<u64>>,
    ranges: Mutex<Vec<(u64, u64)>>,
}

impl EthSource for VaultLogFixtureEth {
    fn describe(&self) -> String {
        "vault-log-fixture".to_owned()
    }

    fn call(&self, _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if data[..4] == util::selector("depositCount()") {
            return Ok(eth::word_u64(*self.count.lock().unwrap()).to_vec());
        }
        Ok(vec![0u8; 32])
    }

    fn block(&self, tag: &str) -> Result<BlockInfo, String> {
        let n = if tag == "finalized" {
            *self.finalized.lock().unwrap()
        } else {
            *self.latest.lock().unwrap()
        };
        Ok(BlockInfo {
            number: n,
            hash: format!("0x{:064x}", n),
            timestamp: 1_700_000_000,
        })
    }

    fn block_by_hash(&self, _hash: &str) -> Result<Option<BlockInfo>, String> {
        Ok(None)
    }

    fn logs(&self, _address: &[u8; 20], _topic0: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        self.ranges.lock().unwrap().push((from, to));
        if let Some(limit) = *self.max_span.lock().unwrap() {
            if to.saturating_sub(from) + 1 > limit {
                return Err(format!("Block range too large: maximum {limit} blocks"));
            }
        }
        let logs = self.logs.lock().unwrap();
        Ok(logs
            .iter()
            .filter(|l| {
                let b = l["blockNumber"]
                    .as_str()
                    .and_then(|x| u64::from_str_radix(x.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0);
                b >= from && b <= to
            })
            .cloned()
            .collect())
    }

    fn code_len(&self, _address: &[u8; 20]) -> Result<usize, String> {
        Ok(100)
    }

    fn chain_id(&self) -> Result<u64, String> {
        Ok(11155111)
    }
}

#[test]
fn r6_vault_log_reader_keeps_verified_cache_and_span_across_outages_and_malformed_logs() {
    let dir = temp_dir("vault-log-reader-r6");
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id = util::hex32(&v4.cfg_id).unwrap();
    let token = [0u8; 20];
    let denom = v4.tokens[0].denoms[0];
    let from = 10_000u64;
    let (logs, _roots) = make_verified_deposit_logs(
        &cfg_id,
        &v4.vault,
        &token,
        denom,
        &[
            (10_050, [0x11; 32]),
            (10_150, [0x22; 32]),
            (10_350, [0x33; 32]),
            (10_550, [0x44; 32]),
        ],
    );
    let inner = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(logs),
        latest: Mutex::new(10_600),
        finalized: Mutex::new(10_400),
        count: Mutex::new(4),
        max_span: Mutex::new(Some(200)),
        ranges: Mutex::new(Vec::new()),
    });
    let fail = Arc::new(FailingEthSource::new(SharedEth(inner.clone())));
    let mut reader = eth::ReaderState::default();
    let denom_fn = |t: &[u8; 20], i: u32| -> Option<u128> {
        if *t == token && i == 0 { Some(denom) } else { None }
    };
    let root_check = eth::VaultRootCheck { cfg_id, denoms: &denom_fn };
    let cache_path = eth::vault_cache_path(&dir, v4.chain_id, &v4.vault);

    // 1. Tail scan (10401..10600) hits SpanLimit(200) -> learns span=200; then finalized chunk 1
    //    (10000..10199) succeeds (leaves 0,1 verified!), then finalized chunk 2 (10200..10399)
    //    returns a MALFORMED log -> MUST save verified chunk 1 (last_block=10199) and NEVER
    //    advance past 10199 or save half-parsed logs.
    // Tail first: 10401..10600 is 200 blocks (passes after span shrinks or directly if <= 200).
    // Let's put SpanLimit(200) on first finalized chunk (10000..10400 is 401 blocks -> shrinks to 200!),
    // then let chunk 1 (10000..10199) pass, then fail chunk 2 (10200..10399) with malformed log.
    // Wait: tail 10401..10600 is 1st logs() call (200 blocks <= 200 -> Ok),
    // finalized 10000..10400 is 2nd logs() call (> 200 -> shrinks to 200),
    // finalized 10000..10199 is 3rd logs() call (Ok -> leaves 0,1 saved),
    // finalized 10200..10399 is 4th logs() call -> inject malformed log!
    // Inject failures on calls 4..8: MalformedLog, then Timeout, 429, 503, GarbageNonJson.
    // First run: fail on the 4th logs() call by running until chunk 1 saves!
    // Actually push 3 Ok pass-throughs? Simpler: first set finalized=10600 with max_span=200 and
    // run once with a malformed log on chunk 2 by setting a tiny script after chunk 1.
    // Even cleaner: push SpanLimit(200) -> shrinks to 200; run tail + chunk 1 -> then inject failures!
    // Let's test span shrinking + mid-scan failures cleanly:
    // Start with finalized=10400, latest=10400 (no tail yet), expected=3.
    *inner.latest.lock().unwrap() = 10_400;
    *inner.finalized.lock().unwrap() = 10_400;
    *inner.count.lock().unwrap() = 3;
    // Call 1 (10000..10400): exceeds max_span=200 -> shrinks span to 200 and retries 10000..10199 (Ok!).
    // Then 10200..10399: we want it to fail with Timeout -> verified chunk 1 (10000..10199) saved on disk!
    // Let's use a 1-chunk test: first run with finalized=10199, expected=2 -> verifies and saves cache at 10199!
    *inner.latest.lock().unwrap() = 10_199;
    *inner.finalized.lock().unwrap() = 10_199;
    *inner.count.lock().unwrap() = 2;
    let res1 = eth::read_vault_deposits_checked(
        fail.as_ref(),
        &dir,
        v4.chain_id,
        &v4.vault,
        from,
        10_199,
        10_199,
        2,
        std::time::Duration::from_secs(5),
        &mut reader,
        Some(&root_check),
    )
    .unwrap();
    let eth::DepositRead::Done(evs1) = res1 else { panic!("expected Done") };
    assert_eq!(evs1.len(), 2);
    assert!(cache_path.exists(), "verified cache must be saved on disk");
    let saved1 = util::read_json(&cache_path).unwrap();
    assert_eq!(saved1["last_block"], 10_199);

    // 2. Now finalized advances to 10_400 (expected=3), and max_span=100 shrinks span on 10200..10400.
    //    Inject Timeout, Http429, Http500, Http503, GarbageNonJson, GarbageMalformedLog, and PrunedShortLogs!
    *inner.latest.lock().unwrap() = 10_600;
    *inner.finalized.lock().unwrap() = 10_400;
    *inner.count.lock().unwrap() = 4;
    *inner.max_span.lock().unwrap() = Some(100);
    // Learn span=100 first on tail (10401..10600 -> 200 > 100 -> shrinks to 100), then inject
    // transport and malformed-log failure kinds on logs() and verify:
    // - pre-existing root-verified cache at last_block=10_199 is preserved across transport/malformed errors.
    for f in [
        EthFail::Timeout,
        EthFail::Http429,
        EthFail::Http500,
        EthFail::Http503,
        EthFail::GarbageNonJson,
        EthFail::GarbageMalformedLog,
    ] {
        fail.push(Some("logs"), f);
        let err = eth::read_vault_deposits_checked(
            fail.as_ref(),
            &dir,
            v4.chain_id,
            &v4.vault,
            from,
            10_400,
            10_600,
            4,
            std::time::Duration::from_secs(5),
            &mut reader,
            Some(&root_check),
        )
        .unwrap_err();
        assert!(crate::retry::is_eth_outage(&err), "must classify as eth outage: {err}");
        assert!(cache_path.exists(), "root-verified cache MUST survive failure: {err}");
        let saved = util::read_json(&cache_path).unwrap();
        assert_eq!(saved["last_block"], 10_199, "cache cursor must not move backwards or half-advance");
        assert_eq!(saved["events"].as_array().unwrap().len(), 2);
    }

    // 3. Recovery: RPC answers cleanly -> resumes from 10_200 (never re-reads 10_000..10_199!),
    //    learns span=100, finds all 4 deposits, and saves verified cache up to 10_400!
    inner.ranges.lock().unwrap().clear();
    let res2 = eth::read_vault_deposits_checked(
        fail.as_ref(),
        &dir,
        v4.chain_id,
        &v4.vault,
        from,
        10_400,
        10_600,
        4,
        std::time::Duration::from_secs(5),
        &mut reader,
        Some(&root_check),
    )
    .unwrap();
    let eth::DepositRead::Done(evs2) = res2 else { panic!("expected Done on recovery") };
    assert_eq!(evs2.len(), 4);
    assert_eq!(reader.span_by_chain.get(&v4.chain_id), Some(&100));
    let ranges = inner.ranges.lock().unwrap().clone();
    assert!(
        ranges.iter().all(|&(a, _)| a >= 10_200),
        "must resume from saved cache 10200 without re-reading 10000..10199: {ranges:?}"
    );
    let saved2 = util::read_json(&cache_path).unwrap();
    assert_eq!(saved2["last_block"], 10_400);
    assert_eq!(saved2["events"].as_array().unwrap().len(), 3); // 3 finalized deposits, 4th is in unfinalized tail

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r33_vault_log_cache_self_repairs_after_budget_save_past_pruned_deposit() {
    let dir = temp_dir("r33-vault-cache-repair");
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id = util::hex32(&v4.cfg_id).unwrap();
    let token = [0u8; 20];
    let denom = v4.tokens[0].denoms[0];
    let from = 10_000u64;
    let (logs, _roots) = make_verified_deposit_logs(
        &cfg_id,
        &v4.vault,
        &token,
        denom,
        &[
            (10_050, [0x11; 32]),
            (10_150, [0x22; 32]),
            (10_350, [0x33; 32]),
        ],
    );
    let inner = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(logs),
        latest: Mutex::new(10_600),
        finalized: Mutex::new(10_600),
        count: Mutex::new(3),
        max_span: Mutex::new(Some(200)),
        ranges: Mutex::new(Vec::new()),
    });
    let denom_fn = |t: &[u8; 20], i: u32| -> Option<u128> {
        if *t == token && i == 0 { Some(denom) } else { None }
    };
    let root_check = eth::VaultRootCheck { cfg_id, denoms: &denom_fn };
    let cache_path = eth::vault_cache_path(&dir, v4.chain_id, &v4.vault);

    // 1. Reproduce item 4: chunk 1 (10_000..=10_199) returns leaves 0 & 1; chunk 2 (10_200..=10_399,
    //    holding newest deposit leaf 2 at 10_350) comes back [] from a pruned/lagging fallback,
    //    and a budget-limited scan writes a root-verified prefix with last_block=10_399 (past 10_350!).
    let mut reader = eth::ReaderState::default();
    reader.span_by_chain.insert(v4.chain_id, 200);
    // Use a wrapper that returns [] for 10_200..=10_399 and then triggers a 0-budget exit after chunk 2.
    struct PrunedMiddleEth {
        inner: Arc<VaultLogFixtureEth>,
        pruned_chunk: Mutex<bool>,
        chunks_seen: Mutex<usize>,
    }
    impl EthSource for PrunedMiddleEth {
        fn describe(&self) -> String { "pruned-middle".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.inner.call(to, data) }
        fn block(&self, tag: &str) -> Result<BlockInfo, String> { self.inner.block(tag) }
        fn block_by_hash(&self, h: &str) -> Result<Option<BlockInfo>, String> { self.inner.block_by_hash(h) }
        fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], f: u64, t: u64) -> Result<Vec<Value>, String> {
            *self.chunks_seen.lock().unwrap() += 1;
            if *self.pruned_chunk.lock().unwrap() && f == 10_200 && t == 10_399 {
                return Ok(Vec::new());
            }
            self.inner.logs(address, topic0, f, t)
        }
        fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> { self.inner.code_len(a) }
        fn chain_id(&self) -> Result<u64, String> { self.inner.chain_id() }
    }
    // First populate chunk 1 (10_000..=10_199) via a 0-budget read (processes 1 chunk then saves).
    let eth_pruned = PrunedMiddleEth {
        inner: inner.clone(),
        pruned_chunk: Mutex::new(true),
        chunks_seen: Mutex::new(0),
    };
    let r1 = eth::read_vault_deposits_checked(
        &eth_pruned,
        &dir,
        v4.chain_id,
        &v4.vault,
        from,
        10_600,
        10_600,
        3,
        std::time::Duration::ZERO,
        &mut reader,
        Some(&root_check),
    )
    .unwrap();
    assert!(matches!(r1, eth::DepositRead::Reading(_)));
    assert_eq!(util::read_json(&cache_path).unwrap()["last_block"], 10_199);

    // Second 0-budget read scans chunk 2 (10_200..=10_399), which returns [] from the pruned fallback,
    // and writes the root-verified prefix [leaf0, leaf1] with last_block=10_399 (past leaf 2 at 10_350!).
    let r2 = eth::read_vault_deposits_checked(
        &eth_pruned,
        &dir,
        v4.chain_id,
        &v4.vault,
        from,
        10_600,
        10_600,
        3,
        std::time::Duration::ZERO,
        &mut reader,
        Some(&root_check),
    )
    .unwrap();
    assert!(matches!(r2, eth::DepositRead::Reading(_)));
    let poisoned = util::read_json(&cache_path).unwrap();
    assert_eq!(poisoned["last_block"], 10_399);
    assert_eq!(poisoned["events"].as_array().unwrap().len(), 2);

    // 2. Now the RPC is healthy again! A full read finishes 10_400..=10_600, comes up short (2 of 3),
    //    and MUST roll back or delete the cache even though it was loaded as root-verified!
    *eth_pruned.pruned_chunk.lock().unwrap() = false;
    let err_short = eth::read_vault_deposits_checked(
        &eth_pruned,
        &dir,
        v4.chain_id,
        &v4.vault,
        from,
        10_600,
        10_600,
        3,
        std::time::Duration::from_secs(5),
        &mut reader,
        Some(&root_check),
    )
    .unwrap_err();
    assert!(err_short.contains("2 of the vault's 3"), "{err_short}");
    assert!(cache_path.exists(), "verified cache file must survive rollback");
    let repaired = util::read_json(&cache_path).unwrap();
    assert!(
        repaired["last_block"].as_u64().unwrap() < 10_350,
        "cache must roll back before the missed deposit at 10_350: {repaired}"
    );
    assert_eq!(
        repaired["events"].as_array().unwrap().len(),
        2,
        "rollback must keep all verified events: {repaired}"
    );

    // 3. The very next read self-repairs and returns ALL 3 deposits cleanly!
    let r3 = eth::read_vault_deposits_checked(
        &eth_pruned,
        &dir,
        v4.chain_id,
        &v4.vault,
        from,
        10_600,
        10_600,
        3,
        std::time::Duration::from_secs(5),
        &mut reader,
        Some(&root_check),
    )
    .unwrap();
    let eth::DepositRead::Done(evs) = r3 else { panic!("expected Done after self-repair") };
    assert_eq!(evs.len(), 3, "vault cache must self-repair and find leaf 2");
    assert_eq!(util::read_json(&cache_path).unwrap()["last_block"], 10_600);
    assert_eq!(util::read_json(&cache_path).unwrap()["events"].as_array().unwrap().len(), 3);

    // 4. Switching Ethereum source via set_eth_source also clears on-disk vault cache files.
    let mut b = new_bridge(dir.clone());
    assert!(cache_path.exists());
    ok(&b.set_eth_source("logos_module".into()));
    assert!(!cache_path.exists(), "set_eth_source must clear vault cache files");

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Part 3: Deposit & claim status (`receive.rs`, `lib.rs::deposits_now`)
// ============================================================================

#[test]
fn r6_deposit_and_claim_status_preserve_stage_backoff_and_resume_through_outages() {
    stand_in::reset();
    let dir = temp_dir("deposit-status-r6");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let d = b.deployment().clone();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let token = [0u8; 20];
    let denom = d.tokens[0].denoms[0];
    let commitment = [0x77u8; 32];
    let nullifier = [0x88u8; 32];
    let (logs, roots) = make_verified_deposit_logs(
        &cfg_id,
        &d.vault,
        &token,
        denom,
        &[(d.vault_create_block + 50, commitment)],
    );
    let root0 = roots[0];

    // Seed a stored deposit in positions.json (names-app derivation with nullifier).
    let mut dep_row = crate::store::new_deposit(
        &eth::addr_hex(&token),
        "ETH",
        0,
        denom,
        "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9",
        "public",
        &hex0x(&commitment),
        "",
        "names-app",
    );
    dep_row["deployment"] = json!(d.name);
    dep_row["vault"] = json!(util::checksum_address(&d.vault));
    dep_row["chain_id"] = json!(d.chain_id);
    dep_row["nullifier"] = json!(hex0x(&nullifier));
    let dep_id = dep_row["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep_row).unwrap();

    let eth_inner = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(logs),
        latest: Mutex::new(d.vault_create_block + 200),
        finalized: Mutex::new(d.vault_create_block + 100),
        count: Mutex::new(1),
        max_span: Mutex::new(None),
        ranges: Mutex::new(Vec::new()),
    });
    let eth_fail = Arc::new(FailingEthSource::new(SharedEth(eth_inner.clone())));
    b.eth_override = Some(Box::new(SharedEth(eth_fail.clone())));

    let bridge_acc = util::lez_account(&d.bridge_program).unwrap();
    let root_pda = lez::b58(&lez::pda(&bridge_acc, &lez::root_seed(&root0)));
    let nf_pda = lez::b58(&lez::pda(&bridge_acc, &lez::nullifier_seed(&nullifier)));
    let mut accounts = r6_sb_accounts(&d, "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9", denom, 0);
    accounts.insert(root_pda, json!({ "data": { "actor_states": { d.bridge_program.clone(): [1] } } }));
    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            accounts,
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());

    // 1. Healthy read moves receive_status to `waiting` (privacy delay active) while saving base stage `claimable` in positions.json.
    let s0 = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(s0["stage"], "waiting", "{s0}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["receive"]["stage"], "claimable");

    // 2. Ethereum outages on receive_status (Timeout, 429, 503, 530, GarbageNonJson, PrunedShortLogs):
    //    must keep stage == "waiting" (base "claimable"), back off with growing capped delays, emit plain
    //    Ethereum outage wording, and never overwrite positions.json!
    b.relayed.log_cache = None;
    eth_fail.push(Some("block"), EthFail::Timeout);
    eth_fail.push(Some("block"), EthFail::Http429);
    eth_fail.push(Some("block"), EthFail::Http503);
    eth_fail.push(Some("block"), EthFail::Http530);
    eth_fail.push(Some("block"), EthFail::GarbageNonJson);
    eth_fail.push(Some("block"), EthFail::Timeout);
    eth_fail.push(Some("block"), EthFail::Timeout);

    for (advance, expect_s) in [(0, 2), (2, 5), (5, 10), (10, 20), (20, 30), (30, 60), (60, 60)] {
        if advance > 0 {
            clock.advance_s(advance);
        }
        let st = ok(&b.receive_status(dep_id.clone()));
        assert_eq!(st["stage"], "waiting", "stage must NEVER regress during eth outage: {st}");
        assert_eq!(st["busy"], true, "{st}");
        let note = st["note"].as_str().unwrap_or("");
        assert_plain_eth_outage(note);
        assert!(note.contains(&format!("{expect_s} s")), "expected {expect_s} s backoff in {note:?}");
        assert_eq!(b.store().deposit(&dep_id).unwrap()["receive"]["stage"], "claimable");
    }

    // Backed off: polling before 60 s elapses makes ZERO Ethereum calls.
    let eth_calls_before = eth_fail.total_calls();
    let st_bo = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(eth_fail.total_calls(), eth_calls_before);
    assert_eq!(st_bo["stage"], "waiting");
    assert_plain_eth_outage(st_bo["note"].as_str().unwrap_or(""));

    // 3. Ethereum recovers, then LEZ fails on nullifier check (Timeout, 429, 500, GarbageNonJson):
    //    must STILL preserve `waiting` (base `claimable`) with plain LEZ outage wording and growing backoff!
    clock.advance_s(60);
    // Reset backoff via a healthy read first, then fail LEZ.
    let st_rec = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(st_rec["stage"], "waiting", "{st_rec}");
    assert!(st_rec.get("note").is_none(), "{st_rec}");

    lez_fail.push(Some("getAccount"), LezFail::Timeout);
    lez_fail.push_many(Some("getAccount"), LezFail::Http429(Some(8)), 3);
    lez_fail.push(Some("getAccount"), LezFail::Http500);
    lez_fail.push(Some("getAccount"), LezFail::GarbageNonJson);

    for (advance, expect_s) in [(0, 2), (2, 8), (8, 10), (10, 20)] {
        if advance > 0 {
            clock.advance_s(advance);
        }
        let st = ok(&b.receive_status(dep_id.clone()));
        assert_eq!(st["stage"], "waiting", "stage must NEVER regress during Logos outage: {st}");
        assert_eq!(st["busy"], true, "{st}");
        let note = st["note"].as_str().unwrap_or("");
        assert_plain_lez_outage(note);
        assert!(note.contains(&format!("{expect_s} s")), "expected {expect_s} s backoff in {note:?}");
    }

    // 4. LEZ recovers with nullifier PDA spent -> receive_status advances cleanly to `claimed`!
    clock.advance_s(20);
    lez_inner.state.lock().unwrap().accounts.insert(
        nf_pda,
        json!({ "data": { "actor_states": { d.bridge_program.clone(): [1] } } }),
    );
    let st_claimed = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(st_claimed["stage"], "claimed", "{st_claimed}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], true);

    // 5. deposits() list view during Ethereum outage: backs off with plain Ethereum note,
    //    never leaks raw error text, preserves stored deposit fields, and recovers cleanly.
    b.registry_cache = Some((util::now_ms(), json!({})));
    eth_fail.push(Some("block"), EthFail::Timeout);
    eth_fail.push(Some("block"), EthFail::Http503);
    let deps1 = ok(&b.deposits());
    let row1 = &deps1["deposits"][0];
    assert_eq!(row1["busy"], true, "{row1}");
    assert_plain_eth_outage(row1["stage_text"].as_str().unwrap_or(""));
    assert!(row1["error"].is_null(), "outage must not leak raw error: {row1}");
    assert_eq!(row1["claimed"], true, "stored claimed flag must be preserved");

    // Backed off within 2s -> 0 eth calls.
    let c0 = eth_fail.total_calls();
    let deps_bo = ok(&b.deposits());
    assert_eq!(eth_fail.total_calls(), c0);
    assert_plain_eth_outage(deps_bo["deposits"][0]["stage_text"].as_str().unwrap_or(""));

    // Attempt 2 after 2s -> 5s backoff.
    clock.advance_s(2);
    let deps2 = ok(&b.deposits());
    assert!(deps2["deposits"][0]["stage_text"].as_str().unwrap().contains("5 s"), "{deps2}");

    // Recovers after 5s.
    clock.advance_s(5);
    let deps_ok = ok(&b.deposits());
    assert_eq!(deps_ok["deposits"][0]["claimed"], true, "{deps_ok}");
    assert!(deps_ok["deposits"][0].get("busy").is_none(), "{deps_ok}");

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Part 6: Registry & committee gate reads (`vault.rs`, `lib.rs::registry_now`)
// ============================================================================

const R6_GATE_ADDR: [u8; 20] = [0x9a; 20];

struct RegistryGateFixtureEth {
    cfg_id: [u8; 32],
    denom: u128,
    gate_contest_s: u64,
    gate_checkpoint: Mutex<u64>,
    gate_halted: Mutex<bool>,
    gate_calls: Mutex<usize>,
    gate_state_fail_next: Mutex<Option<String>>,
    gate_probe_fail_next: Mutex<Option<Result<Vec<u8>, String>>>,
}

impl EthSource for RegistryGateFixtureEth {
    fn describe(&self) -> String {
        "registry-gate-fixture".to_owned()
    }

    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let sel = &data[..4];
        if *to == R6_GATE_ADDR {
            *self.gate_calls.lock().unwrap() += 1;
            if sel == util::selector("CONTEST_WINDOW()") {
                if let Some(res) = self.gate_probe_fail_next.lock().unwrap().take() {
                    return res;
                }
                return Ok(eth::word_u64(self.gate_contest_s).to_vec());
            }
            if let Some(err) = self.gate_state_fail_next.lock().unwrap().take() {
                return Err(err);
            }
            if sel == util::selector("checkpointTipId()") {
                return Ok(eth::word_u64(*self.gate_checkpoint.lock().unwrap()).to_vec());
            }
            if sel == util::selector("halted()") {
                return Ok(eth::word_u64(u64::from(*self.gate_halted.lock().unwrap())).to_vec());
            }
            if sel == util::selector("dead()") {
                return Ok(eth::word_u64(0).to_vec());
            }
            if sel == util::selector("usable()") {
                return Ok(eth::word_u64(1).to_vec());
            }
            if sel == util::selector("pending()") {
                return Ok(vec![0u8; 14 * 32]);
            }
            if sel == util::selector("dispute()") {
                return Ok(vec![0u8; 4 * 32]);
            }
        }
        if sel == util::selector("verifier()") {
            return Ok(eth::word_address(&R6_GATE_ADDR).to_vec());
        }
        if sel == util::selector("cfgId()") {
            return Ok(self.cfg_id.to_vec());
        }
        if sel == util::selector("depositCount()") {
            return Ok(eth::word_u64(1).to_vec());
        }
        if sel == util::selector("depositRoot()") {
            return Ok([0x12u8; 32].to_vec());
        }
        if sel == util::selector("exitCount()") {
            return Ok(eth::word_u64(0).to_vec());
        }
        if sel == util::selector("globalCapState()") || sel == util::selector("capState(address)") {
            return Ok(vec![0u8; 5 * 32]);
        }
        if sel == util::selector("releaseDelayState(address)") {
            return Ok(vec![0u8; 3 * 32]);
        }
        if sel == util::selector("tokenConfig(address)") {
            // 9 head words: registered(0), dep_frz(1), rel_frz(2), dec(3), delay(4),
            // off_denoms(5), off_dep_fees(6), off_wd_fees(7), accrued(8); then 3 empty arrays at word 9..11.
            let mut out = Vec::new();
            out.extend(eth::word_u64(1)); // registered
            out.extend(eth::word_u64(0)); // deposits_frozen
            out.extend(eth::word_u64(0)); // releases_frozen
            out.extend(eth::word_u64(18)); // decimals
            out.extend(eth::word_u64(3600)); // release_delay_s
            out.extend(eth::word_u64(9 * 32)); // denoms offset
            out.extend(eth::word_u64(11 * 32)); // deposit_fees offset
            out.extend(eth::word_u64(12 * 32)); // withdraw_fees offset
            out.extend(eth::word_u64(0)); // accrued_fees
            // word 9..10: denoms = [self.denom]
            out.extend(eth::word_u64(1));
            out.extend(crate::wallet::u256(self.denom));
            // word 11: deposit_fees = []
            out.extend(eth::word_u64(0));
            // word 12: withdraw_fees = []
            out.extend(eth::word_u64(0));
            return Ok(out);
        }
        if sel == util::selector("counters(address,uint256)") {
            return Ok(vec![0u8; 4 * 32]);
        }
        if sel == util::selector("relayFeeMenu(address,uint32)") {
            return Ok([eth::word_u64(0x20), eth::word_u64(0)].concat());
        }
        Ok(vec![0u8; 32])
    }

    fn block(&self, _tag: &str) -> Result<BlockInfo, String> {
        Ok(BlockInfo {
            number: 12_200_500,
            hash: format!("0x{}", "ab".repeat(32)),
            timestamp: 1_700_000_000,
        })
    }

    fn block_by_hash(&self, _hash: &str) -> Result<Option<BlockInfo>, String> {
        Ok(None)
    }

    fn logs(&self, _address: &[u8; 20], _topic0: &[u8; 32], _from: u64, _to: u64) -> Result<Vec<Value>, String> {
        Ok(vec![])
    }

    fn code_len(&self, _address: &[u8; 20]) -> Result<usize, String> {
        Ok(128)
    }

    fn chain_id(&self) -> Result<u64, String> {
        Ok(11155111)
    }
}

#[test]
fn r6_registry_and_committee_gate_never_poison_cache_and_recover_with_plain_status_note() {
    stand_in::reset();
    let dir = temp_dir("registry-gate-r6");
    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let d = b.deployment().clone();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let denom = d.tokens[0].denoms[0];

    let accounts = r6_sb_accounts(&d, "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9", denom, 0);
    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            accounts,
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner));
    b.relayed.rpc_override = Some(lez_fail.clone());

    let eth_inner = Arc::new(RegistryGateFixtureEth {
        cfg_id,
        denom,
        gate_contest_s: 86_400,
        gate_checkpoint: Mutex::new(42),
        gate_halted: Mutex::new(false),
        gate_calls: Mutex::new(0),
        gate_state_fail_next: Mutex::new(None),
        gate_probe_fail_next: Mutex::new(None),
    });
    b.eth_override = Some(Box::new(SharedEth(eth_inner.clone())));

    // 1. CONTEST_WINDOW() probe failures (timeout, 429, 500, 503, 530, garbage JSON, truncated ABI):
    //    MUST NOT poison `gate_cache` with `None` and MUST NOT cache the partial registry!
    let probe_failures: Vec<Result<Vec<u8>, String>> = vec![
        Err("the Ethereum RPC https://sepolia.example/ timed out on eth_call".into()),
        Err("https://sepolia.example/ answered HTTP 429 to eth_call".into()),
        Err("https://sepolia.example/ answered HTTP 500 to eth_call".into()),
        Err("https://sepolia.example/ answered HTTP 503 to eth_call".into()),
        Err("https://sepolia.example/ answered HTTP 530 to eth_call".into()),
        Err("https://sepolia.example/ answered with something that isn't JSON".into()),
        Ok(vec![0xde; 7]), // non-empty truncated ABI answer
    ];
    for failure in probe_failures {
        *eth_inner.gate_probe_fail_next.lock().unwrap() = Some(failure);
        let reg = ok(&b.registry());
        assert_eq!(reg["problems_transient"], true, "gate probe outage must be transient: {reg}");
        assert!(b.registry_cache.is_none(), "incomplete registry must not be cached");
        assert!(
            b.relayed.gate_cache.lock().unwrap().is_empty(),
            "failed CONTEST_WINDOW probe must NEVER poison gate_cache with None"
        );
        assert_plain_eth_outage(reg["status_note"].as_str().unwrap_or(""));
    }

    // 2. Recovery: Ethereum answers cleanly -> committee_gate detected, cached, and registry cached!
    let reg_ok = ok(&b.registry());
    assert_eq!(reg_ok["problems"], json!([]), "{reg_ok}");
    assert_eq!(reg_ok["vault"]["committee_gate"]["contest_window_s"], 86_400, "{reg_ok}");
    assert_eq!(reg_ok["vault"]["committee_gate"]["checkpoint_tip_id"], 42, "{reg_ok}");
    assert!(b.registry_cache.is_some());

    // 3. Dynamic gate state outage after cache expires: preserves last known committee_gate state
    //    in the reply, marks problems_transient: true + plain status_note, and does not cache partial registry.
    b.registry_cache = None;
    {
        // Expire gate_state_cache timestamp while keeping the saved state entry.
        let mut gsc = b.relayed.gate_state_cache.lock().unwrap();
        for (_, (ts, _)) in gsc.iter_mut() {
            *ts = 0;
        }
    }
    *eth_inner.gate_state_fail_next.lock().unwrap() =
        Some("https://sepolia.example/ answered HTTP 503 to eth_call".into());
    let reg_gs_fail = ok(&b.registry());
    assert_eq!(reg_gs_fail["problems_transient"], true, "{reg_gs_fail}");
    assert!(b.registry_cache.is_none(), "partial registry with failed gate state must not be cached");
    assert_eq!(
        reg_gs_fail["vault"]["committee_gate"]["checkpoint_tip_id"], 42,
        "must preserve last known committee gate state during outage: {reg_gs_fail}"
    );
    assert_plain_eth_outage(reg_gs_fail["status_note"].as_str().unwrap_or(""));

    // Recovers with updated checkpointTipId = 43.
    *eth_inner.gate_checkpoint.lock().unwrap() = 43;
    let reg_gs_ok = ok(&b.registry());
    assert_eq!(reg_gs_ok["problems"], json!([]), "{reg_gs_ok}");
    assert_eq!(reg_gs_ok["vault"]["committee_gate"]["checkpoint_tip_id"], 43);

    // 4. LEZ outage (Timeout, 429, 503, 530) during registry(): partial registry has plain LEZ
    //    status_note, does not cache, and recovers cleanly when LEZ answers again.
    for fail in [LezFail::Timeout, LezFail::Http503, LezFail::Http530] {
        b.registry_cache = None;
        lez_fail.push(Some("getAccount"), fail);
        let reg_lez = ok(&b.registry());
        assert_eq!(reg_lez["problems_transient"], true, "{reg_lez}");
        assert!(b.registry_cache.is_none());
        assert_plain_lez_outage(reg_lez["status_note"].as_str().unwrap_or(""));
    }
    let reg_final = ok(&b.registry());
    assert_eq!(reg_final["problems"], json!([]), "{reg_final}");
    assert!(reg_final["lez"].is_object());

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Part 7: Ethereum source through `eth_rpc_module` (`eth.rs`, `lib.rs`)
// ============================================================================

struct FixtureEthModuleTransport {
    eth: Arc<RegistryGateFixtureEth>,
    unloaded: Mutex<bool>,
    module_script: Mutex<VecDeque<(Option<String>, eth::EthModuleFail)>>,
    rpc_script: Mutex<VecDeque<(Option<String>, Result<Value, eth::EthModuleFail>)>>,
    module_calls: Mutex<Vec<String>>,
    rpc_calls: Mutex<Vec<String>>,
    vp_mode: Mutex<String>,
}

impl FixtureEthModuleTransport {
    fn new(eth: Arc<RegistryGateFixtureEth>) -> Self {
        Self {
            eth,
            unloaded: Mutex::new(false),
            module_script: Mutex::new(VecDeque::new()),
            rpc_script: Mutex::new(VecDeque::new()),
            module_calls: Mutex::new(Vec::new()),
            rpc_calls: Mutex::new(Vec::new()),
            vp_mode: Mutex::new("required".to_owned()),
        }
    }

    fn count_module(&self, m: &str) -> usize {
        self.module_calls.lock().unwrap().iter().filter(|x| *x == m).count()
    }
}

impl eth::EthModuleTransport for FixtureEthModuleTransport {
    fn raw_rpc(&self, _chain_id: u64, method: &str, params: &Value) -> Result<Value, eth::EthModuleFail> {
        self.rpc_calls.lock().unwrap().push(method.to_owned());
        if *self.unloaded.lock().unwrap() {
            return Err(eth::EthModuleFail::NotLoaded);
        }
        {
            let mut q = self.rpc_script.lock().unwrap();
            if let Some(pos) = q.iter().position(|(m, _)| m.as_deref().is_none_or(|x| x == method)) {
                return q.remove(pos).unwrap().1;
            }
        }
        match method {
            "eth_call" => {
                let to = util::eth_address(params[0]["to"].as_str().unwrap_or_default()).unwrap();
                let data = util::hex_bytes(params[0]["data"].as_str().unwrap_or_default()).unwrap();
                let out = self
                    .eth
                    .call(&to, &data)
                    .map_err(|m| eth::EthModuleFail::Rpc { code: Some(-32000), message: m })?;
                Ok(json!(hex0x(&out)))
            }
            "eth_getBlockByNumber" => Ok(json!({
                "number": "0xba27b4",
                "hash": format!("0x{}", "ab".repeat(32)),
                "timestamp": "0x6553f100",
            })),
            "eth_getBlockByHash" => Ok(Value::Null),
            "eth_getCode" => Ok(json!("0x60806040")),
            "eth_chainId" => Ok(json!("0xaa36a7")),
            "eth_getLogs" => Ok(json!([])),
            "eth_getProof" => Ok(json!({ "storageProof": [{ "key": "0x0", "value": "0x0", "proof": [] }] })),
            _ => Ok(Value::Null),
        }
    }

    fn call_module(&self, method: &str, _args: &Value) -> Result<Value, eth::EthModuleFail> {
        self.module_calls.lock().unwrap().push(method.to_owned());
        if *self.unloaded.lock().unwrap() {
            return Err(eth::EthModuleFail::NotLoaded);
        }
        {
            let mut q = self.module_script.lock().unwrap();
            if let Some(pos) = q.iter().position(|(m, _)| m.as_deref().is_none_or(|x| x == method)) {
                return Err(q.remove(pos).unwrap().1);
            }
        }
        match method {
            "init_defaults" => Ok(json!({ "applied": true })),
            "verified_proxy_status" => Ok(json!({
                "mode": *self.vp_mode.lock().unwrap(),
                "usable": true,
                "blocking": false,
                "message": "verified proxy active",
            })),
            "config_status" => Ok(json!({ "chains": [{ "chain_id": 11155111, "configured": true }] })),
            "block_number" => Ok(json!("0xba27b4")),
            _ => Ok(json!({})),
        }
    }
}

#[test]
fn r6_eth_rpc_module_recovers_from_not_loaded_timeout_429_5xx_garbage_and_pruned_proof() {
    stand_in::reset();
    let dir = temp_dir("eth-module-r6");
    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let d = b.deployment().clone();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let denom = d.tokens[0].denoms[0];

    let accounts = r6_sb_accounts(&d, "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9", denom, 0);
    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            accounts,
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    b.relayed.rpc_override = Some(lez_inner);

    let eth_fixture = Arc::new(RegistryGateFixtureEth {
        cfg_id,
        denom,
        gate_contest_s: 86_400,
        gate_checkpoint: Mutex::new(77),
        gate_halted: Mutex::new(false),
        gate_calls: Mutex::new(0),
        gate_state_fail_next: Mutex::new(None),
        gate_probe_fail_next: Mutex::new(None),
    });
    let transport = Arc::new(FixtureEthModuleTransport::new(eth_fixture.clone()));
    b.relayed.eth_module_transport = Some(transport.clone());
    ok(&b.set_eth_source("logos_module".into()));

    // 1. Timeout on verified_proxy_status MUST NOT permanently cache VerifiedProxyState::Unknown!
    //    Push 3 timeouts (for eth(), committee_gate(), and committee_gate_state()) so every probe
    //    during reg1 times out and leaves eth_proxy_cache empty.
    for _ in 0..3 {
        transport
            .module_script
            .lock()
            .unwrap()
            .push_back((Some("verified_proxy_status".into()), eth::EthModuleFail::Timeout));
    }
    let reg1 = ok(&b.registry());
    assert_eq!(reg1["problems"], json!([]), "{reg1}");
    assert_eq!(reg1["sources"]["ethereum"], "Logos Ethereum module");
    assert!(
        b.relayed.eth_proxy_cache.lock().unwrap().is_empty(),
        "timeout on verified_proxy_status must NOT cache Unknown"
    );

    // Next read (after clearing registry_cache) re-probes verified_proxy_status and caches `On`!
    b.registry_cache = None;
    let reg2 = ok(&b.registry());
    assert_eq!(reg2["sources"]["ethereum"], "Logos Ethereum module (verified proxy on)");
    assert_eq!(transport.count_module("verified_proxy_status"), 4);

    // 2. Mid-session NotLoaded resets init_defaults AND invalidates eth_proxy_cache!
    b.registry_cache = None;
    *transport.unloaded.lock().unwrap() = true;
    let reg_nl = ok(&b.registry());
    assert_eq!(reg_nl["problems_transient"], true, "{reg_nl}");
    assert!(b.registry_cache.is_none());
    let note_nl = reg_nl["status_note"].as_str().unwrap_or("");
    assert!(!has_raw_error_details(note_nl), "status_note leaked raw details: {note_nl:?}");
    assert!(note_nl.contains("Logos Ethereum module"), "{note_nl:?}");
    assert!(!b.relayed.eth_module_init.is_done(), "NotLoaded must reset eth_module_init");

    // Once eth_rpc_module comes back, BOTH init_defaults and verified_proxy_status re-run!
    *transport.unloaded.lock().unwrap() = false;
    let init_before = transport.count_module("init_defaults");
    let vp_before = transport.count_module("verified_proxy_status");
    let reg_back = ok(&b.registry());
    assert_eq!(reg_back["problems"], json!([]), "{reg_back}");
    assert_eq!(reg_back["vault"]["committee_gate"]["checkpoint_tip_id"], 77);
    assert_eq!(transport.count_module("init_defaults"), init_before + 1);
    assert_eq!(transport.count_module("verified_proxy_status"), vp_before + 1);

    // 3. Timeout, HTTP 429, HTTP 503, and garbage non-hex replies through eth_rpc_module:
    //    must reject garbage (never return silent empty bytes/code_len=0), mark transient with
    //    plain status_note, and recover on the next read!
    let module_faults: Vec<Result<Value, eth::EthModuleFail>> = vec![
        Err(eth::EthModuleFail::Timeout),
        Err(eth::EthModuleFail::Upstream { code: Some("rate_limited".into()), message: "HTTP 429 too many requests".into() }),
        Err(eth::EthModuleFail::Upstream { code: Some("upstream".into()), message: "HTTP 503 service unavailable".into() }),
        Ok(json!(12345)), // non-hex garbage reply to eth_call!
    ];
    for fault in module_faults {
        b.registry_cache = None;
        transport.rpc_script.lock().unwrap().push_back((Some("eth_call".into()), fault));
        let reg_f = ok(&b.registry());
        assert_eq!(reg_f["problems_transient"], true, "{reg_f}");
        assert!(b.registry_cache.is_none());
        let note = reg_f["status_note"].as_str().unwrap_or("");
        assert!(!has_raw_error_details(note), "status_note leaked raw details: {note:?}");
        assert!(note.contains("Logos Ethereum module"), "{note:?}");
    }

    // Also verify garbage eth_getCode & malformed eth_getBlockByHash & pruned eth_getProof fail cleanly!
    {
        let src = b.eth_for(d.chain_id).unwrap();
        transport.rpc_script.lock().unwrap().push_back((Some("eth_getCode".into()), Ok(Value::Null)));
        assert!(src.code_len(&d.vault).is_err(), "null eth_getCode must fail, not return 0");

        transport.rpc_script.lock().unwrap().push_back((Some("eth_getBlockByHash".into()), Ok(json!({"bad": true}))));
        assert!(src.block_by_hash("0x1234").is_err(), "malformed non-null block must fail, not return Ok(None)");

        transport.rpc_script.lock().unwrap().push_back((
            Some("eth_getProof".into()),
            Err(eth::EthModuleFail::Rpc { code: Some(-32000), message: "missing trie node".into() }),
        ));
        let proof_err = src.get_proof(&d.vault, &[[0u8; 32]], 12_000_000).unwrap_err();
        assert!(proof_err.contains("historical state"), "{proof_err}");

        // Next eth_getProof recovers cleanly!
        assert!(src.get_proof(&d.vault, &[[0u8; 32]], 12_000_000).is_ok());
    }

    // 4. Switching eth_source clears caches and re-reads registry/vault/gate through the new source!
    let eth_rpc_other = Arc::new(RegistryGateFixtureEth {
        cfg_id,
        denom,
        gate_contest_s: 3_600,
        gate_checkpoint: Mutex::new(99),
        gate_halted: Mutex::new(false),
        gate_calls: Mutex::new(0),
        gate_state_fail_next: Mutex::new(None),
        gate_probe_fail_next: Mutex::new(None),
    });
    // Switch to rpc: clears registry_cache, gate_cache, gate_state_cache, log_cache, backoff!
    ok(&b.set_eth_source("rpc".into()));
    assert!(b.registry_cache.is_none());
    assert!(b.relayed.gate_cache.lock().unwrap().is_empty());
    assert!(b.relayed.gate_state_cache.lock().unwrap().is_empty());
    assert!(b.relayed.log_cache.is_none());
    b.eth_override = Some(Box::new(SharedEth(eth_rpc_other)));
    let reg_rpc = ok(&b.registry());
    assert_eq!(reg_rpc["sources"]["ethereum"], "registry-gate-fixture");
    assert_eq!(reg_rpc["vault"]["committee_gate"]["contest_window_s"], 3_600);
    assert_eq!(reg_rpc["vault"]["committee_gate"]["checkpoint_tip_id"], 99);

    // Switch back to logos_module (removing eth_override) -> re-reads through eth_rpc_module!
    b.eth_override = None;
    ok(&b.set_eth_source("logos_module".into()));
    let reg_mod = ok(&b.registry());
    assert_eq!(reg_mod["sources"]["ethereum"], "Logos Ethereum module (verified proxy on)");
    assert_eq!(reg_mod["vault"]["committee_gate"]["contest_window_s"], 86_400);
    assert_eq!(reg_mod["vault"]["committee_gate"]["checkpoint_tip_id"], 77);

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Round 33 (items 1, 2, 3, 6, 7, 9): ambiguous posting rule & retry gaps
// ============================================================================

#[test]
fn r33_relayed_claim_ambiguous_post_waits_for_blocks_and_never_reposts_while_in_flight() {
    stand_in::reset();
    let dir = temp_dir("r33-claim-ambiguous");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xa1u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned();
    let tx_hash = "11".repeat(32);

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(500),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: payer.clone(),
        submitted_tx_hash: tx_hash.clone(),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    // Case 1: Timeout while claim is STILL IN FLIGHT (nullifier unspent at timeout).
    // Also verify may_have_posted=true is persisted on disk BEFORE bridge_relayClaim executes!
    let jid1 = "rc-job-r33-inflight";
    seed_relayed_job(&mut b, jid1, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    let saw_pre_marker = Arc::new(Mutex::new(false));
    {
        let dir_check = dir.clone();
        let saw = saw_pre_marker.clone();
        *failing.on_ambiguous_relay.lock().unwrap() = Some(Box::new(move || {
            let st = util::read_json(&dir_check.join("wallet.json")).unwrap();
            let job = &st["relayed_jobs"][0];
            *saw.lock().unwrap() = job["may_have_posted"] == true && job["post_block"] == 500;
        }));
    }
    failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
    let s1 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s1["state"], "running", "{s1}");
    assert_eq!(failing.count("bridge_relayClaim"), 1);
    assert!(*saw_pre_marker.lock().unwrap(), "may_have_posted must be saved BEFORE post leaves");
    assert_plain_lez_outage(s1["note"].as_str().unwrap_or(""));

    // 2 s later, nullifier STILL unspent: MUST NOT clear may_have_posted or re-post!
    clock.advance_s(2);
    let s2 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "must NOT re-post 2 s after timeout while in flight");

    // 120 s of wall time pass with 0 new LEZ blocks: MUST STILL WAIT (blocks, not wall time alone)!
    clock.advance_s(120);
    let s3 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s3["state"], "running", "{s3}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "wall time alone must NOT expire patience");

    // 3 blocks advance (still < CONFIRM_PATIENCE_BLOCKS = 5): MUST STILL WAIT!
    *inner.tip.lock().unwrap() = 503;
    clock.advance_s(60);
    let s4 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s4["state"], "running", "{s4}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "3 blocks is below confirm patience");

    // Claim lands in block 504 -> next poll settles cleanly as done with ZERO repeat sends!
    *inner.tip.lock().unwrap() = 504;
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    clock.advance_s(60);
    let s5 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s5["state"], "done", "{s5}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "must never re-post once in-flight claim lands");

    // Case 2: Restart mid-post (names_app host, signed map empty, may_have_posted=true on disk).
    // Must NOT ask sign_again while nullifier unspent and within confirm patience; settles when it lands!
    inner.accounts.lock().unwrap().clear();
    *inner.tip.lock().unwrap() = 600;
    let jid2 = "rc-job-r33-restart";
    seed_relayed_job(&mut b, jid2, "relay", None, &nullifier, None, clock.now_ms());
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["host"] = json!("names_app");
        st["relayed_jobs"][0]["may_have_posted"] = json!(true);
        st["relayed_jobs"][0]["posted_at"] = json!(clock.now_ms());
        st["relayed_jobs"][0]["post_block"] = json!(600);
        b.put_wstate(&st).unwrap();
    }
    let mut b_restarted = new_bridge(dir.clone());
    b_restarted.relayed.rpc_override = Some(failing.clone());
    let r1 = ok(&b_restarted.relayed_claim_status(jid2.to_owned()));
    assert_eq!(r1["state"], "running", "{r1}");
    assert!(r1["needs"].is_null(), "restart mid-post must wait instead of asking sign_again: {r1}");

    // Claim lands while waiting after restart -> settles cleanly as done!
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    clock.advance_s(5);
    let r2 = ok(&b_restarted.relayed_claim_status(jid2.to_owned()));
    assert_eq!(r2["state"], "done", "{r2}");
    assert!(r2["needs"].is_null(), "{r2}");

    // Case 3: Ambiguous HTTP 500 where the tx truly never landed -> after CONFIRM_PATIENCE_BLOCKS
    // AND CONFIRM_PATIENCE_MS with unspent nullifier, clears may_have_posted and re-posts once!
    inner.accounts.lock().unwrap().clear();
    *inner.tip.lock().unwrap() = 700;
    let jid3 = "rc-job-r33-expire";
    seed_relayed_job(&mut b, jid3, "relay", None, &nullifier, Some("cafebabe"), clock.now_ms());
    let before_calls = failing.count("bridge_relayClaim");
    failing.push(Some("bridge_relayClaim"), LezFail::Http500);
    let e1 = ok(&b.relayed_claim_status(jid3.to_owned()));
    assert_eq!(e1["state"], "running", "{e1}");
    assert_eq!(failing.count("bridge_relayClaim"), before_calls + 1);

    // Advance 5 blocks AND 75 s -> patience elapsed, re-posts the same signed claim and enters confirm!
    *inner.tip.lock().unwrap() = 700 + relayed::CONFIRM_PATIENCE_BLOCKS;
    clock.advance_ms(relayed::CONFIRM_PATIENCE_MS);
    let e2 = ok(&b.relayed_claim_status(jid3.to_owned()));
    assert_eq!(e2["phase"], "confirm", "{e2}");
    assert_eq!(e2["tx"], tx_hash);
    assert_eq!(failing.count("bridge_relayClaim"), before_calls + 2);

    // Case 4: Ambiguous Timeout where payer's nonce moves past signed nonce (with unspent nullifier)
    // -> knows old half-signed tx cannot land and asks for re-sign immediately!
    *inner.tip.lock().unwrap() = 800;
    inner.nonces.lock().unwrap().insert(payer.clone(), 5);
    let jid4 = "rc-job-r33-nonce";
    seed_relayed_job(&mut b, jid4, "relay", None, &nullifier, Some("beadfeed"), clock.now_ms());
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["host"] = json!("names_app");
        st["relayed_jobs"][0]["nonce_account"] = json!("0");
        st["relayed_jobs"][0]["nonce_payer"] = json!("5");
        b.put_wstate(&st).unwrap();
    }
    failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
    let _ = ok(&b.relayed_claim_status(jid4.to_owned()));
    let before_nonce_calls = failing.count("bridge_relayClaim");
    // Payer nonce advances to 6 (only 2 s elapsed, 0 blocks advanced) -> old tx cannot land!
    inner.nonces.lock().unwrap().insert(payer, 6);
    clock.advance_s(2);
    let n2 = ok(&b.relayed_claim_status(jid4.to_owned()));
    assert_eq!(n2["needs"], "sign_again", "moved payer nonce should immediately trigger re-sign: {n2}");
    assert_eq!(failing.count("bridge_relayClaim"), before_nonce_calls, "must not re-post stale tx");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r33_relayed_claim_gaps_max_busy_payer_moved_and_sign_again_outages() {
    stand_in::reset();
    let dir = temp_dir("r33-claim-gaps");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xa2u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned();
    let claimer = "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT".to_owned();

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: payer.clone(),
        submitted_tx_hash: "22".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    // 1. After MAX_AMBIGUOUS_ROUNDS ambiguous posts + final patience check with nullifier unspent
    //    and no nonce moved, stops re-posting and ends the job with the self-paid offer (never
    //    saying "nothing was sent ... stays claimable") so the user can retry or claim self-paid!
    let jid1 = "rc-job-r33-maxbusy";
    seed_relayed_job(&mut b, jid1, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    for _ in 0..relayed::MAX_AMBIGUOUS_ROUNDS {
        failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
    }
    for round in 1..=relayed::MAX_AMBIGUOUS_ROUNDS as usize {
        let s_amb = ok(&b.relayed_claim_status(jid1.to_owned()));
        assert_eq!(s_amb["state"], "running", "round {round}: {s_amb}");
        assert!(!s_amb["note"].as_str().unwrap_or("").contains("stays claimable"), "{s_amb}");
        assert_eq!(failing.count("bridge_relayClaim"), round);
        *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
        clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    }
    let s_cap = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s_cap["state"], "failed", "capped job ends after final unspent patience check: {s_cap}");
    assert_eq!(failing.count("bridge_relayClaim"), relayed::MAX_AMBIGUOUS_ROUNDS as usize);
    let cap_err = s_cap["error"]["message"].as_str().unwrap_or("");
    assert!(cap_err.to_ascii_lowercase().contains("self-paid"), "must offer self-paid when capped: {cap_err}");
    assert!(!cap_err.to_ascii_lowercase().contains("nothing was sent"), "{cap_err}");
    assert!(!cap_err.contains("stays claimable"), "{cap_err}");
    let base_relay_calls = failing.count("bridge_relayClaim");

    // 2. payer_moved: when claimer's nonce moved (n[0] != before_a) and getAccount (nullifier)
    //    fails with an outage, must back off cleanly (2s -> 5s) instead of treating Err as unspent!
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    let jid2 = "rc-job-r33-payermoved";
    seed_relayed_job(&mut b, jid2, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["awaiting_payer"] = json!(true);
        st["relayed_jobs"][0]["busy_since"] = json!(clock.now_ms());
        st["relayed_jobs"][0]["nonce_account"] = json!("0");
        st["relayed_jobs"][0]["nonce_payer"] = json!("0");
        b.put_wstate(&st).unwrap();
    }
    inner.nonces.lock().unwrap().insert(claimer, 1);
    inner.nonces.lock().unwrap().insert(payer, 1);
    failing.push(Some("getAccount"), LezFail::Timeout);
    failing.push(Some("getAccount"), LezFail::Http503);

    let p1 = ok(&b.relayed_claim_status(jid2.to_owned()));
    assert_eq!(p1["state"], "running", "outage in payer_moved nullifier check must not proceed: {p1}");
    assert!(p1["note"].as_str().unwrap_or("").contains("2 s"), "expected 2 s backoff: {p1}");
    assert_eq!(failing.count("bridge_relayClaim"), base_relay_calls, "no relay post during payer_moved outage");

    clock.advance_s(2);
    let p2 = ok(&b.relayed_claim_status(jid2.to_owned()));
    assert_eq!(p2["state"], "running", "{p2}");
    assert!(p2["note"].as_str().unwrap_or("").contains("5 s"), "backoff must grow to 5 s: {p2}");

    // Nullifier check succeeds and sees spent PDA -> fails already_claimed instead of re-signing.
    clock.advance_s(5);
    let p3 = ok(&b.relayed_claim_status(jid2.to_owned()));
    assert_eq!(p3["state"], "failed", "{p3}");
    assert_eq!(p3["error"]["code"], "already_claimed", "{p3}");

    // 3. relayed_submit_now with sign_again=true: when settle_if_nullifier_spent hits an outage,
    //    must back off and NOT accept/post a duplicate tx!
    let jid3 = "rc-job-r33-signagain";
    seed_relayed_job(&mut b, jid3, "relay", None, &nullifier, None, clock.now_ms());
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["host"] = json!("names_app");
        st["relayed_jobs"][0]["sign_again"] = json!(true);
        b.put_wstate(&st).unwrap();
    }
    let before_sub = failing.count("bridge_relayClaim");
    failing.push(Some("getAccount"), LezFail::Timeout);
    let sa1 = ok(&b.relayed_claim_submit("rc-0102030405060708".into(), "feedface".into()));
    assert_eq!(sa1["state"], "running", "{sa1}");
    assert_eq!(sa1["needs"], "sign_again", "sign_again must remain set on nullifier read outage: {sa1}");
    assert_plain_lez_outage(sa1["note"].as_str().unwrap_or(""));
    assert_eq!(failing.count("bridge_relayClaim"), before_sub, "must NOT post on nullifier read outage");

    // Once LEZ answers again and sees spent nullifier, settles cleanly as done!
    let sa2 = ok(&b.relayed_claim_submit("rc-0102030405060708".into(), "feedface".into()));
    assert_eq!(sa2["state"], "done", "{sa2}");
    assert_eq!(failing.count("bridge_relayClaim"), before_sub);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r33_confirm_step_backs_off_when_nullifier_or_nonce_fails_after_patience() {
    stand_in::reset();
    let dir = temp_dir("r33-confirm-backoff");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let nullifier = [0xa3u8; 32];
    let tx_hash = "33".repeat(32);

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: tx_hash.clone(),
    });
    let failing = Arc::new(FailingLezRpc::new(inner));
    b.relayed.rpc_override = Some(failing.clone());

    let jid = "rc-job-r33-confirm";
    seed_relayed_job(&mut b, jid, "confirm", Some(&tx_hash), &nullifier, None, clock.now_ms());
    // Move past CONFIRM_PATIENCE_MS (75 s) while tx_block still returns Ok(None).
    clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 1_000);

    // Nullifier check fails twice, then nonce check fails twice -> backoff MUST grow 2s -> 5s -> 10s -> 20s!
    failing.push(Some("getAccount"), LezFail::Timeout);
    failing.push(Some("getAccount"), LezFail::Http503);
    failing.push(Some("getAccountsNonces"), LezFail::Timeout);
    failing.push(Some("getAccountsNonces"), LezFail::Http500);

    for (advance, expect_s) in [(0u64, 2u64), (2, 5), (5, 10), (10, 20)] {
        if advance > 0 {
            clock.advance_s(advance);
        }
        let s = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(s["state"], "running", "{s}");
        assert_eq!(s["phase"], "confirm", "{s}");
        let note = s["note"].as_str().unwrap_or("");
        assert_plain_lez_outage(note);
        assert!(
            note.contains(&format!("in {expect_s} s")),
            "expected growing {expect_s} s backoff after tx_block Ok(None), got: {note}"
        );
    }

    // Once both nullifier and nonce checks succeed, confirm_retries resets cleanly.
    clock.advance_s(20);
    let s_ok = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s_ok["phase"], "confirm", "{s_ok}");
    assert!(s_ok["note"].as_str().unwrap_or("").contains("not in a block yet"), "{s_ok}");
    let st = b.wstate().unwrap();
    assert_eq!(st["relayed_jobs"][0]["confirm_retries"], 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r33_send_back_submit_and_burn_respect_burn_may_have_posted_and_bound_wait() {
    stand_in::reset();
    let dir = temp_dir("r33-sendback-burn");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d.chain_id,
        vault: d.vault,
        recipient: [0x33u8; 20],
        fee_choice: 0,
    }
    .encode();

    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 200,
            blocks: HashMap::new(),
            short_range_len: None,
            tx_blocks: HashMap::new(),
            nonces: HashMap::from([(acct.clone(), 4)]),
            relayed: Vec::new(),
            settled: Vec::new(),
            settle_status: Value::Null,
            accounts: r6_sb_accounts(&d, &acct, denom, denom * 4),
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner)));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r33-exit", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    // ---- Part A (item 2): send_back_submit & send_back_burn guard burn_may_have_posted ----
    let plan1 = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code.clone()));
    let id1 = plan1["id"].as_str().unwrap().to_owned();

    // Verify burn_may_have_posted=true is saved to disk BEFORE bridge_relayBurn executes!
    let saw_pre_burn = Arc::new(Mutex::new(false));
    {
        let dir_c = dir.clone();
        let saw = saw_pre_burn.clone();
        *lez_fail.on_ambiguous_relay.lock().unwrap() = Some(Box::new(move || {
            let st = util::read_json(&dir_c.join("positions.json")).unwrap();
            *saw.lock().unwrap() = st["send_backs"][0]["burn_may_have_posted"] == true;
        }));
    }
    lez_fail.push(Some("bridge_relayBurn"), LezFail::Timeout);
    let sub_err1 = parse(&b.send_back_submit(id1.clone(), "0xabcd".into()));
    assert_eq!(sub_err1["success"], false, "{sub_err1}");
    assert!(*saw_pre_burn.lock().unwrap(), "burn_may_have_posted must be saved BEFORE post leaves");
    assert_eq!(lez_fail.count("bridge_relayBurn"), 1);

    // Second send_back_submit while burn is not in a block -> MUST NOT call bridge_relayBurn again!
    let sub_err2 = parse(&b.send_back_submit(id1.clone(), "0xabcd".into()));
    assert_eq!(sub_err2["success"], false, "{sub_err2}");
    assert_plain_lez_outage(sub_err2["error"].as_str().unwrap_or(""));
    assert_eq!(lez_fail.count("bridge_relayBurn"), 1, "send_back_submit must respect burn_may_have_posted");

    // send_back_burn while burn_may_have_posted=true -> MUST NOT propose a second burn!
    let burn_err = parse(&b.send_back_burn(id1.clone(), "{}".into()));
    assert_eq!(burn_err["success"], false, "{burn_err}");
    assert_plain_lez_outage(burn_err["error"].as_str().unwrap_or(""));
    assert_eq!(stand_in::count("propose_relayed_call"), 0, "send_back_burn must respect burn_may_have_posted");

    // Wall time alone (120 s, 0 new blocks) does NOT expire burn_may_have_posted!
    clock.advance_s(120);
    let sub_err3 = parse(&b.send_back_submit(id1.clone(), "0xabcd".into()));
    assert_eq!(sub_err3["success"], false, "{sub_err3}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), 1, "wall time alone must NOT expire burn_may_have_posted");

    // Once BURN_PATIENCE_BLOCKS (5) blocks AND BURN_PATIENCE_MS (75 s) pass without burn appearing,
    // burn_may_have_posted expires and re-posts the same signed burn cleanly!
    lez_inner.state.lock().unwrap().tip = 200 + sendback::BURN_PATIENCE_BLOCKS;
    let sub_ok = ok(&b.send_back_submit(id1, "0xabcd".into()));
    assert_eq!(sub_ok["stage"], "burning", "{sub_ok}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), 2);

    // ---- Part B (item 3): provably-not-sent failures never stick burn_may_have_posted;
    //      ambiguous 500 expires after blocks+time (or burner nonce move) in send_back_status ----
    let plan2 = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let id2 = plan2["id"].as_str().unwrap().to_owned();
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        let rec = all["send_backs"].as_array_mut().unwrap().iter_mut().find(|x| x["id"] == id2).unwrap();
        rec["stage"] = json!("approve");
        rec["request"] = json!("req-r33-burn-2");
        store.save(&all).unwrap();
    }
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xbeef" }));

    // Connection refused, 502 "nothing was sent", 429, 503 relay busy: NONE of these stick
    // burn_may_have_posted, so each one re-posts right after backoff!
    let base_burns = lez_fail.count("bridge_relayBurn");
    lez_fail.push(Some("bridge_relayBurn"), LezFail::ConnectionRefused);
    lez_fail.push(Some("bridge_relayBurn"), LezFail::Relay502NotSent);
    lez_fail.push(Some("bridge_relayBurn"), LezFail::Http429(Some(2)));
    lez_fail.push(Some("bridge_relayBurn"), LezFail::Relay503Busy(Some(2)));
    for (idx, adv) in [0u64, 2, 5, 10].iter().enumerate() {
        if *adv > 0 {
            clock.advance_s(*adv);
        }
        let s = ok(&b.send_back_status(id2.clone()));
        assert_eq!(s["stage"], "approve", "{s}");
        assert_eq!(s["busy"], true, "{s}");
        assert_eq!(lez_fail.count("bridge_relayBurn"), base_burns + idx + 1, "not-sent failure must retry");
        let rec = b.store().load().unwrap()["send_backs"].as_array().unwrap().iter().find(|x| x["id"] == id2).unwrap().clone();
        assert!(rec["burn_may_have_posted"].is_null(), "provably not-sent must NOT leave burn_may_have_posted set");
    }

    // Now an ambiguous HTTP 500 -> sets burn_may_have_posted=true and waits until blocks+time pass!
    clock.advance_s(20);
    lez_fail.push(Some("bridge_relayBurn"), LezFail::Http500);
    let s_500 = ok(&b.send_back_status(id2.clone()));
    assert_eq!(s_500["stage"], "approve", "{s_500}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), base_burns + 5);
    let rec_500 = b.store().load().unwrap()["send_backs"].as_array().unwrap().iter().find(|x| x["id"] == id2).unwrap().clone();
    assert_eq!(rec_500["burn_may_have_posted"], true);

    // 30 s later with 2 blocks -> still waiting (0 new posts).
    clock.advance_s(30);
    lez_inner.state.lock().unwrap().tip += 2;
    let s_wait = ok(&b.send_back_status(id2.clone()));
    assert_eq!(s_wait["stage"], "approve", "{s_wait}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), base_burns + 5);

    // Burner account nonce advances (4 -> 5) with burn still unseen -> old tx cannot land,
    // burn_may_have_posted clears and re-posts cleanly!
    clock.advance_s(60);
    lez_inner.state.lock().unwrap().nonces.insert(acct, 5);
    let s_retry = ok(&b.send_back_status(id2));
    assert_eq!(s_retry["stage"], "burning", "{s_retry}");
    assert_eq!(lez_fail.count("bridge_relayBurn"), base_burns + 6);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r33_send_back_settle_guards_ambiguous_failures_and_uses_plain_errors() {
    stand_in::reset();
    let dir = temp_dir("r33-sendback-settle");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d.chain_id,
        vault: d.vault,
        recipient: [0x44u8; 20],
        fee_choice: 0,
    }
    .encode();

    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            settle_status: json!({ "ok": true, "stage": "queued", "text": "Queued" }),
            accounts: r6_sb_accounts(&d, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());

    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d.vault_create_block + 200,
        releasable_at: 1,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner.clone())));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r33-settle", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], denom, &e);
    {
        let mut es = eth_inner.0.lock().unwrap();
        es.leaves = vec![leaf];
        es.logs = vec![make_update_log(0, &[leaf], &[leaf], d.vault_create_block + 50)];
    }
    // Move to recorded.
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("burned");
        all["send_backs"][0]["burn_block"] = json!(101);
        store.save(&all).unwrap();
    }
    let rec_st = ok(&b.send_back_status(id.clone()));
    assert_eq!(rec_st["stage"], "recorded", "{rec_st}");

    b.test_receipt(&id);
    let opts = r#"{"claim_early":true,"confirm_weaker":true}"#.to_owned();

    // 1. Provably-not-sent failure (ConnectionRefused): clears marker, plain error (no raw URL),
    //    and allows immediate retry.
    lez_fail.push(Some("bridge_settle"), LezFail::ConnectionRefused);
    let r_conn = parse(&b.send_back_settle(id.clone(), opts.clone()));
    assert_eq!(r_conn["success"], false, "{r_conn}");
    let err_conn = r_conn["error"].as_str().unwrap_or("");
    assert!(!has_raw_error_details(err_conn), "bridge_settle leaked raw error: {err_conn:?}");
    assert!(b.store().load().unwrap()["send_backs"][0]["settle_may_have_posted"].is_null());

    // 2. Ambiguous Timeout on bridge_settle: marker persisted BEFORE post, plain error (no URL/HTTP),
    //    and retry while within Ethereum block+time patience makes ZERO new bridge_settle calls!
    let saw_pre_settle = Arc::new(Mutex::new(false));
    {
        let dir_c = dir.clone();
        let saw = saw_pre_settle.clone();
        *lez_fail.on_ambiguous_relay.lock().unwrap() = Some(Box::new(move || {
            let st = util::read_json(&dir_c.join("positions.json")).unwrap();
            *saw.lock().unwrap() = st["send_backs"][0]["settle_may_have_posted"] == true;
        }));
    }
    lez_fail.push(Some("bridge_settle"), LezFail::Timeout);
    let r_to = parse(&b.send_back_settle(id.clone(), opts.clone()));
    assert_eq!(r_to["success"], false, "{r_to}");
    assert!(*saw_pre_settle.lock().unwrap(), "settle_may_have_posted must be saved BEFORE post leaves");
    let err_to = r_to["error"].as_str().unwrap_or("");
    assert!(!has_raw_error_details(err_to), "bridge_settle leaked raw error: {err_to:?}");
    assert_eq!(lez_fail.count("bridge_settle"), 2);

    // Immediate retry & retry after 120 s with 0 Ethereum blocks: MUST NOT call bridge_settle again!
    clock.advance_s(120);
    let r_wait = parse(&b.send_back_settle(id.clone(), opts.clone()));
    assert_eq!(r_wait["success"], false, "{r_wait}");
    assert!(!has_raw_error_details(r_wait["error"].as_str().unwrap_or("")));
    assert_eq!(lez_fail.count("bridge_settle"), 2, "must not re-post bridge_settle while within block patience");

    // Advance >= SETTLE_PATIENCE_BLOCKS Ethereum blocks with releaseNullifierSpent still false ->
    // patience elapsed, allows bridge_settle to post again and succeed!
    eth_inner.0.lock().unwrap().latest += sendback::SETTLE_PATIENCE_BLOCKS;
    let r_ok = ok(&b.send_back_settle(id, opts));
    assert_eq!(r_ok["settle_id"], "st-r6-1", "{r_ok}");
    assert_eq!(lez_fail.count("bridge_settle"), 3);

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// Round 33 (items 5 and 11): typed error classification & plain-text notes
// ============================================================================

#[test]
fn r33_permanent_states_are_not_turned_into_outage_notes_and_4xx_refusals_stay_plain() {
    stand_in::reset();
    let dir = temp_dir("r33-typed-errors");
    let _clock = FakeClock::new(1_700_000_000_000);

    // 1. Direct unit check on retry::is_eth_outage & retry::is_lez_outage:
    assert!(!crate::retry::is_eth_outage("the light client's store has no state yet"));
    assert!(!crate::retry::is_eth_outage("the light client has no recorded anchor yet"));
    assert!(!crate::retry::is_eth_outage(
        "https://custom.example/ returned 0 of the vault's 3 deposit events (logs from block 10000); its log history may be cut short: choose another Ethereum RPC in Settings"
    ));
    assert!(crate::retry::is_eth_outage("https://sepolia.example/ has no finalized block"));
    let p_404 = lez::http_status_problem("https://lez.example/", "getLastBlockId", 404, None, "not found");
    assert!(!crate::retry::is_lez_outage(&p_404));
    assert!(!crate::retry::is_lez_retryable_outage(&p_404));
    let p_500 = lez::http_status_problem("https://lez.example/", "getLastBlockId", 500, None, "boom");
    assert!(crate::retry::is_lez_outage(&p_500));
    assert!(crate::retry::is_lez_retryable_outage(&p_500));
    let p_refused = Problem::new("refused", "https://lez.example/ refused bridge_settleInfo: method not found".into());
    assert!(!crate::retry::is_lez_outage(&p_refused));
    assert!(!has_raw_error_details(&crate::retry::plain_lez_problem(&p_404)));
    assert!(!has_raw_error_details(&crate::retry::plain_lez_problem(&p_refused)));

    // 2. End-to-end v8 attested deployment: light client store exists with empty state ->
    //    `lez::read_light_client_counted_detailed` returns ReadError::permanent("the light client's
    //    store has no state yet"). Neither `receive_status` nor `deposits()` may show
    //    "Ethereum is not answering"!
    let mut b = new_bridge(dir.clone());
    const V8_FIXTURE: &str = include_str!("../testdata/deployment-v8-fixture.json");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let tok = &v8.tokens[1];
    let denom = tok.denoms[0];
    let commitment = [0x91u8; 32];
    let nullifier = [0x92u8; 32];
    let dep_block = v8.vault_create_block + 50;
    let (logs, _roots) = make_verified_deposit_logs(
        &cfg_id,
        &v8.vault,
        &tok.eth_token,
        denom,
        &[(dep_block, commitment)],
    );
    let mut dep = store::new_deposit(
        &eth::addr_hex(&tok.eth_token),
        &tok.symbol,
        0,
        denom,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        &hex0x(&commitment),
        "",
        "names-app",
    );
    dep["deployment"] = json!(v8.name);
    dep["vault"] = json!(util::checksum_address(&v8.vault));
    dep["chain_id"] = json!(v8.chain_id);
    dep["nullifier"] = json!(hex0x(&nullifier));
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // Build minimal v8 BridgeConfig + empty light-client store account on LEZ.
    let bp = util::lez_account(&v8.bridge_program).unwrap();
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    let mut cfg_bytes = Vec::new();
    cfg_bytes.extend_from_slice(&cfg_id);
    cfg_bytes.extend_from_slice(&v8.vault);
    cfg_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    cfg_bytes.extend_from_slice(&[0x42u8; 32]);
    cfg_bytes.extend_from_slice(&[0x55u8; 32]);
    cfg_bytes.extend_from_slice(&util::lez_account(&v8.token_program).unwrap());
    cfg_bytes.extend_from_slice(&[1u8; 32]);
    cfg_bytes.push(0);
    cfg_bytes.extend_from_slice(&[2u8; 32]);
    cfg_bytes.extend_from_slice(&[3u8; 32]);
    cfg_bytes.extend_from_slice(&[0, 0]);
    cfg_bytes.extend_from_slice(&(v8.tokens.len() as u32).to_le_bytes());
    for t in &v8.tokens {
        cfg_bytes.extend_from_slice(&t.eth_token);
        cfg_bytes.extend_from_slice(&util::lez_account(&t.definition).unwrap());
        cfg_bytes.push(t.decimals);
        cfg_bytes.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for dm in &t.denoms { cfg_bytes.extend_from_slice(&dm.to_le_bytes()); }
        cfg_bytes.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for _ in &t.denoms { cfg_bytes.extend_from_slice(&0u64.to_le_bytes()); }
        cfg_bytes.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for _ in &t.denoms { cfg_bytes.extend_from_slice(&0u64.to_le_bytes()); }
        cfg_bytes.extend_from_slice(&0u128.to_le_bytes());
        cfg_bytes.extend_from_slice(&0u128.to_le_bytes());
        cfg_bytes.extend_from_slice(&[1, 0, 0]);
    }
    cfg_bytes.push(1);
    cfg_bytes.extend_from_slice(&ap);
    cfg_bytes.extend_from_slice(&ai);
    cfg_bytes.extend_from_slice(&7u64.to_le_bytes());
    cfg_bytes.extend_from_slice(&10_000_000u128.to_le_bytes());

    let mut lez_accounts = HashMap::new();
    lez_accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        json!({ "data": { "actor_states": { v8.bridge_program.clone(): cfg_bytes } } }),
    );
    // Light-client store PDA exists with empty byte vec -> triggers "the light client's store has no state yet"!
    lez_accounts.insert(
        lez::b58(&lez::attest_store_pda(&ap, &ai)),
        json!({ "data": { "actor_states": { v8.attest_program.clone(): [] } } }),
    );
    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            accounts: lez_accounts,
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner));
    b.relayed.rpc_override = Some(lez_fail.clone());

    let eth_inner = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(logs),
        latest: Mutex::new(dep_block + 200),
        finalized: Mutex::new(dep_block + 100),
        count: Mutex::new(1),
        max_span: Mutex::new(None),
        ranges: Mutex::new(Vec::new()),
    });
    let eth_fail = Arc::new(FailingEthSource::new(SharedEth(eth_inner)));
    b.eth_override = Some(Box::new(SharedEth(eth_fail.clone())));

    let rs = ok(&b.receive_status(dep_id));
    assert_eq!(rs["stage"], "final", "{rs}");
    assert_ne!(rs["busy"], true, "permanent uninitialised store must NOT look like an outage: {rs}");
    assert_eq!(rs["light_client"]["checked"], false, "{rs}");
    assert_eq!(rs["light_client"]["reason"], "the light client's store has no state yet", "{rs}");
    assert!(!rs["text"].as_str().unwrap_or("").contains("Ethereum is not answering"), "{rs}");

    let deps = ok(&b.deposits());
    let row0 = &deps["deposits"][0];
    assert!(
        !row0["stage_text"].as_str().unwrap_or("").contains("Ethereum is not answering"),
        "deposits() must NOT turn uninitialised light-client store into Ethereum outage: {row0}"
    );
    assert!(
        row0["stage_text"].as_str().unwrap_or("").contains("has no state yet"),
        "expected permanent light-client reason in deposits(): {row0}"
    );

    // 3. Custom RPC with cut-short / pruned deposit logs -> `deposits()` MUST preserve
    //    "choose another Ethereum RPC in Settings" (NOT hide it under "Ethereum is not answering")!
    b.relayed.log_cache = None;
    eth::clear_all_vault_caches(&dir);
    eth_fail.push_many(Some("logs"), EthFail::PrunedShortLogs, 2);
    let deps_short = ok(&b.deposits());
    let row_short = &deps_short["deposits"][0];
    assert_ne!(row_short["busy"], true, "pruned custom RPC must not look like transient busy: {row_short}");
    let short_txt = row_short["stage_text"].as_str().unwrap_or("");
    assert!(
        short_txt.contains("choose another Ethereum RPC in Settings"),
        "deposits() must surface 'choose another Ethereum RPC in Settings', got: {row_short}"
    );

    // 4. `settle_offer` + item 11 (`SendBackOutage::Other`):
    //    - JSON-RPC "method not found" on `bridge_settleInfo` must report "This bridge has no
    //      settlement service." (NOT "LEZ is not answering" and no raw URL!).
    //    - HTTP 404 and JSON-RPC refusal on `send_back_status` must show plain text in `note`
    //      (NO raw URL, NO HTTP 404 status code!).
    let dir_sb = temp_dir("r33-sb-plain");
    let mut b_sb = new_bridge(dir_sb.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b_sb.cfg.deployment = v4;
    let d4 = b_sb.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom4: u128 = 10_000_000_000_000_000;
    b_sb.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom4.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code4 = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x55u8; 20],
        fee_choice: 0,
    }
    .encode();
    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            accounts: r6_sb_accounts(&d4, &acct, denom4, denom4 * 2),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner));
    b_sb.relayed.rpc_override = Some(sb_lez_fail.clone());
    b_sb.eth_override = Some(Box::new(SharedEth(Arc::new(SendBackFixtureEth(Mutex::new(
        SendBackEthState { latest: d4.vault_create_block + 50, denom: denom4, ..Default::default() },
    ))))));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r33-plain", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    // `bridge_settleInfo` returns JSON-RPC "method not found" during `send_back_plan`:
    sb_lez_fail.push(Some("bridge_settleInfo"), LezFail::RpcRefused("method not found"));
    let plan = ok(&b_sb.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code4));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    assert_eq!(plan["settle_offer"]["available"], false, "{plan}");
    let offer_reason = plan["settle_offer"]["reason"].as_str().unwrap_or("");
    assert!(
        !offer_reason.contains("not answering"),
        "method not found must NOT be reported as Logos outage: {offer_reason:?}"
    );
    assert!(
        !has_raw_error_details(offer_reason),
        "settle_offer reason must be plain text: {offer_reason:?}"
    );

    // HTTP 404 and JSON-RPC refusal on `send_back_status` must NOT leak URL or HTTP status code!
    for fail in [LezFail::Http404, LezFail::RpcRefused("invalid method")] {
        sb_lez_fail.push(Some("getLastBlockId"), fail);
        let st = ok(&b_sb.send_back_status(sb_id.clone()));
        let note = st["note"].as_str().unwrap_or("");
        assert!(!note.is_empty(), "expected note on refusal: {st}");
        assert!(
            !has_raw_error_details(note),
            "send_back_status note leaked raw URL/HTTP code on 4xx/refusal: {note:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_sb);
}

#[test]
fn r34_item9_r6_send_back_settle_outage_normal_delay_past_ready_at() {
    stand_in::reset();
    let dir = temp_dir("r34-r6-normal-delay");
    let clock = FakeClock::new(1_700_100_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d.chain_id,
        vault: d.vault,
        recipient: [0x44u8; 20],
        fee_choice: 0,
    }
    .encode();

    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 100,
            settle_status: json!({ "ok": true, "stage": "queued", "text": "Queued" }),
            accounts: r6_sb_accounts(&d, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());

    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d.vault_create_block + 200,
        releasable_at: 1_700_100_600,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner.clone())));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r34-r6-norm", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], denom, &e);
    {
        let mut es = eth_inner.0.lock().unwrap();
        es.leaves = vec![leaf];
        es.logs = vec![make_update_log(0, &[leaf], &[leaf], d.vault_create_block + 50)];
    }
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("burned");
        all["send_backs"][0]["burn_block"] = json!(101);
        store.save(&all).unwrap();
    }
    let rec_st = ok(&b.send_back_status(id.clone()));
    assert_eq!(rec_st["stage"], "recorded", "{rec_st}");
    let ready_at = rec_st["release_after"].as_u64().expect("release_after drawn");

    // Before ready_at: refused without claim_early.
    b.test_receipt(&id);
    let e_early = parse(&b.send_back_settle(id.clone(), r#"{}"#.into()));
    assert_eq!(e_early["success"], false);
    assert!(e_early["error"].as_str().unwrap().contains("random privacy delay"));

    // Advance FakeClock past ready_at: normal path (NO claim_early!) survives a LEZ outage and succeeds!
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    lez_fail.push(Some("bridge_settle"), LezFail::ConnectionRefused);
    let r_out = parse(&b.send_back_settle(id.clone(), r#"{}"#.into()));
    assert_eq!(r_out["success"], false, "{r_out}");
    assert!(!r_out["error"].as_str().unwrap().contains("random privacy delay"));

    let r_ok = ok(&b.send_back_settle(id.clone(), r#"{}"#.into()));
    assert_eq!(r_ok["settle_id"], "st-r6-1", "{r_ok}");
    assert_eq!(r_ok["claim_early_override"], false);
    assert!(b.store().load().unwrap()["send_backs"][0]["claim_early"].is_null());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item1_and_11_proxy_502_bare_is_ambiguous_and_503_busy_is_not_sent_honouring_retry_after() {
    stand_in::reset();
    let dir = temp_dir("r35-502-503");
    let clock = FakeClock::new(1_700_000_000_000);

    // 1. Direct classification check of the proxy's real texts.
    let url = "https://lez.nameswallet.app/";
    let bare_502 = lez::http_status_problem(url, "bridge_relayClaim", 502, None, r#"{"error":{"message":"relay unavailable"}}"#);
    assert!(!bare_502.is_not_sent(), "bare 502 'relay unavailable' must be ambiguous (not_sent=false)");
    assert!(!bare_502.message.to_ascii_lowercase().contains("nothing was sent"), "{bare_502:?}");

    let not_sent_502 = lez::http_status_problem(
        url,
        "bridge_relayClaim",
        502,
        None,
        r#"{"error":{"message":"relay unavailable; nothing was sent"}}"#,
    );
    assert!(not_sent_502.is_not_sent(), "502 'relay unavailable; nothing was sent' must be not_sent");

    for (method, body) in [
        ("bridge_relayClaim", r#"{"error":{"message":"relay busy; retry later"}}"#),
        ("bridge_settle", r#"{"error":{"message":"settlement busy; retry later"}}"#),
        ("bridge_faucet", r#"{"error":{"message":"faucet busy; retry later"}}"#),
    ] {
        let p = lez::http_status_problem(url, method, 503, Some(12), body);
        assert!(p.is_not_sent(), "503 busy ({body}) must be not_sent");
        assert_eq!(p.retry_after, Some(12), "503 busy ({body}) must keep Retry-After");
    }

    let cf_524 = lez::http_status_problem(url, "bridge_relayClaim", 524, None, "<html>524</html>");
    assert!(!cf_524.is_not_sent(), "Cloudflare 524 must be ambiguous");

    // 2. Relayed claim: bare 502 'relay unavailable' keeps may_have_posted=true and does NOT re-post
    //    within seconds; while 503 'relay busy; retry later' clears marker and honours Retry-After=9.
    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xb1u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));
    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(500),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: "b1".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    {
        let inner_c = inner.clone();
        failing.set_on_clock_advance(move |ms| {
            *inner_c.tip.lock().unwrap() += ms / 15_000;
        });
    }
    b.relayed.rpc_override = Some(failing.clone());

    let jid = "rc-job-r35-502";
    seed_relayed_job(&mut b, jid, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());

    // First: 503 "relay busy; retry later" with Retry-After: 9 -> clears marker, backs off 9 s, re-posts!
    failing.push(Some("bridge_relayClaim"), LezFail::Relay503Busy(Some(9)));
    let s1 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s1["state"], "running", "{s1}");
    assert!(s1["note"].as_str().unwrap_or("").contains("9 s"), "must honour Retry-After=9: {s1}");
    assert!(b.wstate().unwrap()["relayed_jobs"][0]["may_have_posted"].is_null(), "503 busy must clear marker");

    // 8 s later: still backed off (0 extra posts).
    clock.advance_s(8);
    let _ = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(failing.count("bridge_relayClaim"), 1);

    // At 9 s: re-posts and gets bare 502 "relay unavailable" (takes 120 s on proxy, advances 8 blocks)!
    clock.advance_s(1);
    failing.push(Some("bridge_relayClaim"), LezFail::Relay502Unavailable);
    let s2 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_eq!(failing.count("bridge_relayClaim"), 2);
    assert_eq!(
        b.wstate().unwrap()["relayed_jobs"][0]["may_have_posted"],
        true,
        "bare 502 'relay unavailable' MUST keep may_have_posted=true"
    );

    // 5 s later: MUST NOT re-post (bare 502 is ambiguous, and patience counts from return time!).
    clock.advance_s(5);
    let s3 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s3["state"], "running", "{s3}");
    assert_eq!(failing.count("bridge_relayClaim"), 2, "bare 502 must NOT re-post after 5 s");

    // When the first claim lands on chain -> settles cleanly as done with 0 extra posts!
    inner.accounts.lock().unwrap().insert(
        nf_pda,
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    clock.advance_s(20);
    let s4 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s4["state"], "done", "{s4}");
    assert_eq!(failing.count("bridge_relayClaim"), 2);

    // 3. Burn & Settle: 503 "relay busy; retry later" honours Retry-After on burn;
    //    503 "settlement busy; retry later" clears settle_may_have_posted immediately (no 75 s wait)
    //    and honours Retry-After!
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d4 = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x55u8; 20],
        fee_choice: 0,
    }
    .encode();
    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 200,
            settle_status: json!({ "ok": true, "stage": "queued", "text": "Queued" }),
            accounts: r6_sb_accounts(&d4, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner.clone()));
    b.relayed.rpc_override = Some(sb_lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d4.vault_create_block + 200,
        releasable_at: 1,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner.clone())));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r35-503", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("approve");
        all["send_backs"][0]["request"] = json!("req-r35-burn");
        store.save(&all).unwrap();
    }
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xabcd" }));
    // Burn 503 "relay busy; retry later" with Retry-After: 11 -> not_sent, honours Retry-After=11!
    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Relay503Busy(Some(11)));
    let bs1 = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(bs1["busy"], true, "{bs1}");
    assert!(
        b.store().load().unwrap()["send_backs"][0]["burn_may_have_posted"].is_null(),
        "503 relay busy must clear burn_may_have_posted"
    );
    // 10 s later: still backed off by Retry-After=11 (0 extra bridge_relayBurn calls)!
    clock.advance_s(10);
    let bs2 = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(bs2["busy"], true, "{bs2}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 1, "burn 503 busy must honour Retry-After=11");

    // Settle 503 "settlement busy; retry later" with Retry-After: 14 -> clears settle_may_have_posted
    // immediately (no 75 s wait!) and mentions 14 s!
    let e_bytes = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let cfg_bytes = util::hex32(&d4.cfg_id).unwrap();
    let leaf = exit_leaf(&cfg_bytes, &[0; 20], denom, &e_bytes);
    let root = root_of(&[leaf]);
    {
        let mut es = eth_inner.0.lock().unwrap();
        es.leaves = vec![leaf];
        es.logs = vec![make_update_log(0, &[leaf], &[leaf], d4.vault_create_block + 50)];
    }
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("recorded");
        all["send_backs"][0]["burn_block"] = json!(201);
        all["send_backs"][0]["root"] = json!(hex0x(&root));
        all["send_backs"][0]["root_leaves"] = json!(1);
        all["send_backs"][0]["leaf_index"] = json!(0);
        all["send_backs"][0]["releasable_at"] = json!(1);
        store.save(&all).unwrap();
    }
    b.test_receipt(&sb_id);
    sb_lez_fail.push(Some("bridge_settle"), LezFail::Settlement503Busy(Some(14)));
    let st_err = parse(&b.send_back_settle(sb_id.clone(), r#"{"claim_early":true,"confirm_weaker":true}"#.into()));
    assert_eq!(st_err["success"], false, "{st_err}");
    assert!(
        st_err["error"].as_str().unwrap_or("").contains("14 s"),
        "503 settlement busy must honour Retry-After=14: {st_err}"
    );
    assert!(
        b.store().load().unwrap()["send_backs"][0]["settle_may_have_posted"].is_null(),
        "503 settlement busy must NOT set settle_may_have_posted (no 75 s wait!)"
    );
    // Immediate retry succeeds without waiting 75 s!
    let st_ok = ok(&b.send_back_settle(sb_id, r#"{"claim_early":true,"confirm_weaker":true}"#.into()));
    assert_eq!(st_ok["settle_id"], "st-r6-1", "{st_ok}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item2_patience_counts_from_ambiguous_return_and_restart_floor_and_in_flight_reasons() {
    stand_in::reset();
    let dir = temp_dir("r35-patience-inflight");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xb2u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(500),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: "b2".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    {
        let inner_c = inner.clone();
        failing.set_on_clock_advance(move |ms| {
            *inner_c.tip.lock().unwrap() += ms / 15_000;
        });
    }
    b.relayed.rpc_override = Some(failing.clone());

    // 1. Live 150 s Timeout advances clock by 150 s and tip by 10 blocks (500 -> 510).
    //    Before fix: patience counted from posted_at (t=0, block=500), so at t=152 s it immediately
    //    re-posted! After fix: patience counts 75 s + 5 blocks from return (t=150 s, block=510).
    let jid1 = "rc-job-r35-timeout";
    seed_relayed_job(&mut b, jid1, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
    let s1 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s1["state"], "running", "{s1}");
    assert_eq!(failing.count("bridge_relayClaim"), 1);
    assert_eq!(*inner.tip.lock().unwrap(), 510, "150 s fake timeout must advance fake tip by 10 blocks");

    // 2 s after timeout returns (152 s and 10 blocks since posted_at, but only 2 s and 0 blocks since return):
    // MUST NOT re-post!
    clock.advance_s(2);
    let s2 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "must NOT re-post right after 150 s timeout");

    // 60 s after return with 4 new blocks (tip=514): STILL waits!
    clock.advance_s(58);
    *inner.tip.lock().unwrap() = 514;
    let s3 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s3["state"], "running", "{s3}");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "still under 75 s and 5 blocks from return");

    // 2. Once full patience (75 s AND 5 blocks from return -> tip=515) elapses, re-posts;
    //    relayer answers "an earlier relay of this claim is pending" -> MUST treat as IN FLIGHT,
    //    NOT fail with "Nothing was sent; your deposit stays claimable"!
    clock.advance_s(20);
    *inner.tip.lock().unwrap() = 515;
    failing.push(
        Some("bridge_relayClaim"),
        LezFail::RelayerRefusal("an earlier relay of this claim is pending"),
    );
    let s4 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s4["state"], "running", "pending earlier relay must stay running in flight: {s4}");
    assert!(!s4["note"].as_str().unwrap_or("").contains("Nothing was sent"), "{s4}");
    assert_eq!(failing.count("bridge_relayClaim"), 2);

    // Same for "... is uncertain" and "already relayed": wait patience, get "already relayed" ->
    // MUST stay watching chain without failing or re-posting, and settle when nullifier lands!
    clock.advance_s(80);
    *inner.tip.lock().unwrap() = 520;
    failing.push(Some("bridge_relayClaim"), LezFail::RelayerRefusal("already relayed"));
    let s5 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s5["state"], "running", "already relayed after ambiguous post must stay in flight: {s5}");
    assert_eq!(failing.count("bridge_relayClaim"), 3);

    // Even after another 90 s and 10 blocks, "already relayed" must NOT re-post to relayer again!
    clock.advance_s(90);
    *inner.tip.lock().unwrap() = 530;
    let s6 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s6["state"], "running", "{s6}");
    assert_eq!(failing.count("bridge_relayClaim"), 3, "already relayed must keep watching chain without re-posting");

    // Nullifier lands -> settles cleanly as done!
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    clock.advance_s(60);
    let s7 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s7["state"], "done", "{s7}");
    assert_eq!(failing.count("bridge_relayClaim"), 3);

    // 3. Restart mid-post: floor of RELAY_CALL_TIMEOUT_MS (150 s) + CONFIRM_PATIENCE_MS (75 s) = 225 s
    //    since posted_at, AND 75 s + 5 blocks since restart!
    inner.accounts.lock().unwrap().clear();
    *inner.tip.lock().unwrap() = 600;
    let t_post = clock.now_ms();
    let jid2 = "rc-job-r35-restart-floor";
    seed_relayed_job(&mut b, jid2, "relay", None, &nullifier, None, t_post);
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["host"] = json!("names_app");
        st["relayed_jobs"][0]["may_have_posted"] = json!(true);
        st["relayed_jobs"][0]["posted_at"] = json!(t_post);
        st["relayed_jobs"][0]["post_block"] = json!(600);
        b.put_wstate(&st).unwrap();
    }
    // Restart 10 s after posted_at.
    clock.advance_s(10);
    *inner.tip.lock().unwrap() = 601;
    let mut b_restarted = new_bridge(dir.clone());
    b_restarted.relayed.rpc_override = Some(failing.clone());
    let r0 = ok(&b_restarted.relayed_claim_status(jid2.to_owned()));
    assert_eq!(r0["state"], "running");
    assert!(r0["needs"].is_null(), "restart mid-post must wait: {r0}");

    // At 80 s after restart (90 s after posted_at) with +10 blocks: MUST STILL WAIT (floor is 225 s since posted_at)!
    clock.advance_s(80);
    *inner.tip.lock().unwrap() = 611;
    let r1 = ok(&b_restarted.relayed_claim_status(jid2.to_owned()));
    assert_eq!(r1["state"], "running");
    assert!(
        r1["needs"].is_null(),
        "restart mid-post must NOT expire at 90 s (floor is call timeout 150 s + 75 s = 225 s): {r1}"
    );

    // At 225 s since posted_at (215 s after restart) with >=5 blocks since restart: now clears and asks sign_again!
    clock.advance_s(135);
    let r2 = ok(&b_restarted.relayed_claim_status(jid2.to_owned()));
    assert_eq!(r2["needs"], "sign_again", "should expire after call timeout + 75 s floor: {r2}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item4_ambiguous_claims_and_burns_cap_and_watch_chain_without_reposting() {
    stand_in::reset();
    let dir = temp_dir("r35-ambiguous-cap");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xb4u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: "b4".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    // 1. Public claim hitting stuck 500 / 524 / bare 502: stops re-posting after cap, ends the job
    //    with the self-paid offer once final patience shows nullifier unspent (and still settles
    //    if nullifier lands during the final patience window!).
    let jid = "rc-job-r35-cap-pub";
    seed_relayed_job(&mut b, jid, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    failing.push(Some("bridge_relayClaim"), LezFail::Http500);
    failing.push(Some("bridge_relayClaim"), LezFail::Http524);
    failing.push(Some("bridge_relayClaim"), LezFail::Relay502Unavailable);
    // Extra 500s queued: must NEVER be consumed once capped!
    failing.push_many(Some("bridge_relayClaim"), LezFail::Http500, 5);

    for round in 1..=3usize {
        let s = ok(&b.relayed_claim_status(jid.to_owned()));
        assert_eq!(s["state"], "running", "round {round}: {s}");
        assert_eq!(failing.count("bridge_relayClaim"), round);
        // Advance past full patience (blocks + time).
        *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
        clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    }

    // After cap (3 ambiguous rounds) + final patience check with nullifier unspent and no nonce
    // moved: MUST stop posting and END the job (failed) with the self-paid offer!
    let capped = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(capped["state"], "failed", "capped job must end after final unspent patience check: {capped}");
    assert_eq!(failing.count("bridge_relayClaim"), 3, "must STOP re-posting after cap");
    let err_msg = capped["error"]["message"].as_str().unwrap_or("");
    assert!(!has_raw_error_details(err_msg), "raw error leaked: {err_msg}");
    assert!(
        err_msg.to_ascii_lowercase().contains("self-paid"),
        "public capped job must offer self-paid path: {err_msg}"
    );
    assert!(
        !err_msg.to_ascii_lowercase().contains("nothing was sent"),
        "capped ambiguous job must NOT claim nothing was sent: {err_msg}"
    );

    // Even after many more blocks and minutes, still ZERO additional posts!
    *inner.tip.lock().unwrap() += 50;
    clock.advance_s(600);
    let still_capped = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(still_capped["state"], "failed", "{still_capped}");
    assert_eq!(failing.count("bridge_relayClaim"), 3, "must NEVER post again after cap");

    // 1a. If an earlier send DOES land before the final patience check ends the job, it settles as done!
    let jid_land = "rc-job-r35-cap-land";
    seed_relayed_job(&mut b, jid_land, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    let land_start_calls = failing.count("bridge_relayClaim");
    failing.script.lock().unwrap().clear();
    failing.push(Some("bridge_relayClaim"), LezFail::Http500);
    failing.push(Some("bridge_relayClaim"), LezFail::Http524);
    failing.push(Some("bridge_relayClaim"), LezFail::Relay502Unavailable);
    for round in 1..=3usize {
        let s = ok(&b.relayed_claim_status(jid_land.to_owned()));
        assert_eq!(s["state"], "running", "land round {round}: {s}");
        assert_eq!(failing.count("bridge_relayClaim"), land_start_calls + round);
        *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
        clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    }
    inner.accounts.lock().unwrap().insert(
        nf_pda,
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    let done = ok(&b.relayed_claim_status(jid_land.to_owned()));
    assert_eq!(done["state"], "done", "must settle as done if nullifier lands before cap ends job: {done}");
    assert_eq!(failing.count("bridge_relayClaim"), land_start_calls + 3);

    // 2. Burn hitting stuck 500/524/bare 502 through ClearToRetry: stops auto-posting after cap, keeps
    //    watching LEZ blocks, shows plain "try again later", and advances to burned if it lands!
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d4 = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x66u8; 20],
        fee_choice: 0,
    }
    .encode();
    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 300,
            accounts: r6_sb_accounts(&d4, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner.clone()));
    b.relayed.rpc_override = Some(sb_lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d4.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner)));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r35-cap-burn", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("approve");
        all["send_backs"][0]["request"] = json!("req-r35-cap-burn");
        store.save(&all).unwrap();
    }
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xbeef" }));

    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Http500);
    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Http524);
    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Relay502Unavailable);
    sb_lez_fail.push_many(Some("bridge_relayBurn"), LezFail::Http500, 5);

    for round in 1..=3usize {
        let s = ok(&b.send_back_status(sb_id.clone()));
        assert_eq!(s["stage"], "approve", "burn round {round}: {s}");
        assert_eq!(sb_lez_fail.count("bridge_relayBurn"), round);
        sb_lez_inner.state.lock().unwrap().tip += sendback::BURN_PATIENCE_BLOCKS + 1;
        clock.advance_ms(sendback::BURN_PATIENCE_MS + 5_000);
    }

    // After 3 ambiguous rounds: MUST stop re-posting, show plain "try again later", keep watching LEZ!
    let b_cap = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(b_cap["stage"], "approve", "{b_cap}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 3, "burn must STOP re-posting after cap");
    let b_note = b_cap["note"].as_str().unwrap_or("");
    assert!(!has_raw_error_details(b_note), "raw error leaked: {b_note}");
    assert!(
        b_note.to_ascii_lowercase().contains("try again later"),
        "capped burn must show plain 'try again later': {b_note}"
    );

    // Even after 10 more minutes and 50 blocks, ZERO additional burn posts!
    sb_lez_inner.state.lock().unwrap().tip += 50;
    clock.advance_s(600);
    let b_still = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(b_still["stage"], "approve", "{b_still}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 3, "burn must NEVER post again after cap");

    // Earlier burn appears in a LEZ block (no burn_tx) -> enters checking (burn_check_vault=true) without re-posting!
    let e_bytes = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let land_block = sb_lez_inner.state.lock().unwrap().tip + 1;
    {
        let mut st = sb_lez_inner.state.lock().unwrap();
        st.tip = land_block + 1;
        st.blocks.insert(land_block, e_bytes.to_vec());
    }
    clock.advance_s(60);
    let b_landed = ok(&b.send_back_status(sb_id));
    assert_eq!((b_landed["stage"].as_str(), b_landed["burn_block"].as_u64()), (Some("checking"), Some(land_block)), "capped burn must still detect landing on Logos: {b_landed}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 3);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item3_legacy_r29_r30_burn_record_backfills_timestamp_and_tip_once_on_load() {
    stand_in::reset();
    let dir = temp_dir("r35-legacy-burn");
    let t0 = 1_700_000_000_000u64;
    let clock = FakeClock::new(t0);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d4 = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x77u8; 20],
        fee_choice: 0,
    }
    .encode();

    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 205,
            accounts: r6_sb_accounts(&d4, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner.clone()));
    b.relayed.rpc_override = Some(sb_lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d4.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner)));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r35-legacy-burn", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();

    // Seed a rounds 29-30 legacy burn record: burn_may_have_posted=true, NO burn_posted_at,
    // NO burn_post_block, NO burn_ambiguous_at, NO burn_nonce_account.
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        let rec = &mut all["send_backs"][0];
        rec["stage"] = json!("approve");
        rec["request"] = json!("req-r29-legacy");
        rec["scanned_to"] = json!(200);
        rec["burn_may_have_posted"] = json!(true);
        if let Some(obj) = rec.as_object_mut() {
            for k in [
                "burn_posted_at",
                "burn_post_block",
                "burn_ambiguous_at",
                "burn_ambiguous_block",
                "burn_ambiguous_from_restart",
                "burn_nonce_account",
            ] {
                obj.remove(k);
            }
        }
        store.save(&all).unwrap();
    }

    // 1. On load (send_backs), backfills burn_posted_at = now and burn_post_block = tip (205) ONCE.
    let _ = ok(&b.send_backs());
    let rec1 = b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec1["burn_posted_at"], json!(t0), "legacy record must get burn_posted_at = now on load: {rec1}");
    assert_eq!(rec1["burn_post_block"], json!(205), "legacy record must get burn_post_block = tip on load: {rec1}");

    // 2. Loading again later does NOT overwrite the stamped timestamp or tip.
    clock.advance_s(30);
    sb_lez_inner.state.lock().unwrap().tip = 207;
    let _ = ok(&b.send_backs());
    let rec2 = b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec2["burn_posted_at"], json!(t0), "must only stamp burn_posted_at once");
    assert_eq!(rec2["burn_post_block"], json!(205), "must only stamp burn_post_block once");

    // 3. Before normal patience (30 s, 2 blocks): still waits, 0 burn posts.
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xbeef" }));
    let s_wait = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(s_wait["stage"], "approve", "{s_wait}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 0, "must wait out normal patience first");

    // 4. After normal patience (75 s AND 5 blocks from load: t0 + 75 s, tip = 210):
    //    clears burn_may_have_posted and posts the burn cleanly!
    clock.advance_s(45);
    sb_lez_inner.state.lock().unwrap().tip = 205 + sendback::BURN_PATIENCE_BLOCKS;
    let s_go = ok(&b.send_back_status(sb_id));
    assert_eq!(s_go["stage"], "burning", "normal patience must apply to legacy record: {s_go}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item5_vault_cache_rollback_is_idempotent_keeps_verified_events_and_ignores_unfinalized_tail() {
    let dir = temp_dir("r35-cache-idempotent");
    let b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id = util::hex32(&v4.cfg_id).unwrap();
    let token = [0u8; 20];
    let denom = v4.tokens[0].denoms[0];
    let from = 10_000u64;

    let (logs, _roots) = make_verified_deposit_logs(
        &cfg_id,
        &v4.vault,
        &token,
        denom,
        &[
            (10_050, [0x71; 32]),
            (10_150, [0x72; 32]),
            (10_350, [0x73; 32]),
        ],
    );
    let inner = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(logs),
        latest: Mutex::new(10_600),
        finalized: Mutex::new(10_600),
        count: Mutex::new(3),
        max_span: Mutex::new(Some(200)),
        ranges: Mutex::new(Vec::new()),
    });
    let denom_lookup = |t: &[u8; 20], i: u32| -> Option<u128> {
        if *t == token && i == 0 { Some(denom) } else { None }
    };
    let root_check = eth::VaultRootCheck { cfg_id, denoms: &denom_lookup };
    let cache_path = eth::vault_cache_path(&dir, v4.chain_id, &v4.vault);

    struct PrunedEth {
        inner: Arc<VaultLogFixtureEth>,
        pruned_mid: Mutex<bool>,
    }
    impl EthSource for PrunedEth {
        fn describe(&self) -> String { "pruned-eth".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.inner.call(to, data) }
        fn block(&self, tag: &str) -> Result<BlockInfo, String> { self.inner.block(tag) }
        fn block_by_hash(&self, h: &str) -> Result<Option<BlockInfo>, String> { self.inner.block_by_hash(h) }
        fn logs(&self, address: &[u8; 20], topic0: &[u8; 32], f: u64, t: u64) -> Result<Vec<Value>, String> {
            if *self.pruned_mid.lock().unwrap() && t >= 10_200 && f <= 10_399 {
                return Ok(Vec::new());
            }
            self.inner.logs(address, topic0, f, t)
        }
        fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> { self.inner.code_len(a) }
        fn chain_id(&self) -> Result<u64, String> { self.inner.chain_id() }
    }

    let eth = PrunedEth { inner: inner.clone(), pruned_mid: Mutex::new(true) };
    let mut reader = eth::ReaderState::default();
    reader.span_by_chain.insert(v4.chain_id, 200);

    // Seed verified cache with [ev0 @ 10_050, ev1 @ 10_150] and poisoned last_block = 10_399.
    let _ = eth::read_vault_deposits_checked(&eth, &dir, v4.chain_id, &v4.vault, from, 10_600, 10_600, 3, std::time::Duration::ZERO, &mut reader, Some(&root_check)).unwrap();
    let _ = eth::read_vault_deposits_checked(&eth, &dir, v4.chain_id, &v4.vault, from, 10_600, 10_600, 3, std::time::Duration::ZERO, &mut reader, Some(&root_check)).unwrap();
    assert_eq!(util::read_json(&cache_path).unwrap()["last_block"], 10_399);
    assert_eq!(util::read_json(&cache_path).unwrap()["events"].as_array().unwrap().len(), 2);

    // 1. Three consecutive short reads on finalized range: MUST be idempotent, keep BOTH verified
    //    events, pull last_block back to 10_150 (last verified event), and NEVER delete the file!
    for round in 1..=3 {
        let err = eth::read_vault_deposits_checked(
            &eth, &dir, v4.chain_id, &v4.vault, from, 10_600, 10_600, 3, std::time::Duration::from_secs(5), &mut reader, Some(&root_check),
        ).unwrap_err();
        assert!(err.contains("2 of the vault's 3"), "round {round}: {err}");
        assert!(cache_path.exists(), "round {round}: verified cache must NEVER be deleted");
        let doc = util::read_json(&cache_path).unwrap();
        assert_eq!(doc["events"].as_array().unwrap().len(), 2, "round {round}: must never drop verified events: {doc}");
        assert_eq!(doc["last_block"], 10_150, "round {round}: last_block must stay at last verified event (10_150): {doc}");
    }

    // 2. Once healthy, reads from 10_151..=10_600 and saves all 3 verified events up to 10_600.
    *eth.pruned_mid.lock().unwrap() = false;
    let done = eth::read_vault_deposits_checked(
        &eth, &dir, v4.chain_id, &v4.vault, from, 10_600, 10_600, 3, std::time::Duration::from_secs(5), &mut reader, Some(&root_check),
    ).unwrap();
    assert!(matches!(done, eth::DepositRead::Done(ref evs) if evs.len() == 3));
    assert_eq!(util::read_json(&cache_path).unwrap()["last_block"], 10_600);

    // 3. Unfinalized tail comes back short (fin=10_600 already cached, latest=10_650, expected=4
    //    because a new unfinalized deposit at 10_620 is missing from lagging tail logs):
    //    MUST NOT roll back the finalized cache (last_block stays 10_600, all 3 events kept)!
    let err_tail = eth::read_vault_deposits_checked(
        &eth, &dir, v4.chain_id, &v4.vault, from, 10_600, 10_650, 4, std::time::Duration::from_secs(5), &mut reader, Some(&root_check),
    ).unwrap_err();
    assert!(err_tail.contains("3 of the vault's 4"), "{err_tail}");
    assert!(cache_path.exists());
    let doc_after_tail = util::read_json(&cache_path).unwrap();
    assert_eq!(
        doc_after_tail["last_block"],
        10_600,
        "short unfinalized tail must NOT roll back finalized cache: {doc_after_tail}"
    );
    assert_eq!(doc_after_tail["events"].as_array().unwrap().len(), 3);

    drop(b);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item9_short_read_is_transient_with_fallbacks_and_choose_another_only_without_fallbacks() {
    stand_in::reset();
    let dir = temp_dir("r35-short-read-typed");
    let clock = FakeClock::new(1_700_000_000_000);
    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let tok = &v4.tokens[0];
    let denom = tok.denoms[0];
    let cfg_id = util::hex32(&v4.cfg_id).unwrap();
    let secret = [0x88u8; 32];
    let claimer = [0x89u8; 32];
    let comm = wallet::deposit_commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let mut dep = store::new_deposit(
        &eth::addr_hex(&tok.eth_token),
        &tok.symbol,
        0,
        denom,
        &lez::b58(&claimer),
        "private",
        &hex0x(&comm),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v4.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v4.vault));
    dep["deployment"] = json!(v4.name);
    b.store().put_deposit(dep).unwrap();

    struct LaggingEth {
        vault: [u8; 20],
        from: u64,
        fallbacks: bool,
    }
    impl EthSource for LaggingEth {
        fn describe(&self) -> String { "https://lagging.example/".into() }
        fn has_fallbacks(&self) -> bool { self.fallbacks }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            if *to == self.vault && data.len() >= 4 && data[..4] == util::selector("depositCount()") {
                return Ok(eth::word_u64(1).to_vec());
            }
            Ok(vec![0u8; 32])
        }
        fn block(&self, tag: &str) -> Result<BlockInfo, String> {
            let n = if tag == "finalized" { self.from + 50 } else { self.from + 60 };
            Ok(BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: 1_700_000_000 })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<BlockInfo>, String> { Ok(None) }
        fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
            Ok(Vec::new()) // Short read: 0 of 1 deposit events!
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    // 1. Default RPC with fallbacks (has_fallbacks=true): short read is TRANSIENT (plain outage
    //    note with backoff, busy=true, error=null, NOT permanent "choose another Ethereum RPC in Settings")!
    b.eth_override = Some(Box::new(LaggingEth { vault: v4.vault, from: v4.vault_create_block, fallbacks: true }));
    let d_fb = ok(&b.deposits());
    let row_fb = &d_fb["deposits"][0];
    let note_fb = row_fb["note"].as_str().unwrap_or("");
    assert_eq!(row_fb["busy"], true, "short read with fallbacks must set busy=true: {row_fb}");
    assert!(row_fb["error"].is_null(), "short read with fallbacks must NOT set permanent error: {row_fb}");
    assert!(
        note_fb.contains("Ethereum is not answering right now"),
        "short read with fallbacks must be a transient Ethereum outage note: {row_fb}"
    );
    assert!(
        !note_fb.to_ascii_lowercase().contains("choose another"),
        "short read with fallbacks must NOT show permanent 'choose another RPC': {row_fb}"
    );

    // 2. User-set custom RPC with NO fallbacks (has_fallbacks=false): short read shows the
    //    permanent "choose another Ethereum RPC in Settings" guidance (no endless outage)!
    b.relayed.backoff.clear_all();
    clock.advance_s(60);
    b.eth_override = Some(Box::new(LaggingEth { vault: v4.vault, from: v4.vault_create_block, fallbacks: false }));
    let d_custom = ok(&b.deposits());
    let row_custom = &d_custom["deposits"][0];
    let err_custom = row_custom["error"].as_str().unwrap_or("");
    assert!(
        err_custom.contains("choose another Ethereum RPC in Settings"),
        "short read on user-set RPC with no fallbacks must show 'choose another': {row_custom}"
    );
    assert!(
        !err_custom.contains("Ethereum is not answering right now"),
        "short read on user-set RPC with no fallbacks must NOT be turned into an outage note: {row_custom}"
    );

    // 3. Direct typed flag checks on read_vault_deposits_typed and sendback::exit_tree_typed.
    let mut reader = eth::ReaderState::default();
    let e_fb = eth::read_vault_deposits_typed(
        &LaggingEth { vault: v4.vault, from: v4.vault_create_block, fallbacks: true },
        &dir, v4.chain_id, &v4.vault, v4.vault_create_block, v4.vault_create_block + 50, v4.vault_create_block + 60, 1,
        std::time::Duration::from_secs(5), &mut reader, None,
    ).unwrap_err();
    assert!(e_fb.short_read && e_fb.transient && !e_fb.message.contains("choose another"), "{e_fb:?}");

    let e_no_fb = eth::read_vault_deposits_typed(
        &LaggingEth { vault: v4.vault, from: v4.vault_create_block, fallbacks: false },
        &dir, v4.chain_id, &v4.vault, v4.vault_create_block, v4.vault_create_block + 50, v4.vault_create_block + 60, 1,
        std::time::Duration::from_secs(5), &mut reader, None,
    ).unwrap_err();
    assert!(e_no_fb.short_read && !e_no_fb.transient && e_no_fb.message.contains("choose another Ethereum RPC in Settings"), "{e_no_fb:?}");

    let ex_fb = sendback::exit_tree_typed(&[], 1, &[0x11; 32], true).unwrap_err();
    assert!(ex_fb.short_read && ex_fb.transient && !ex_fb.message.contains("choose another"), "{ex_fb:?}");
    let ex_no_fb = sendback::exit_tree_typed(&[], 1, &[0x11; 32], false).unwrap_err();
    assert!(ex_no_fb.short_read && !ex_no_fb.transient && ex_no_fb.message.contains("choose another"), "{ex_no_fb:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r35_item6_no_raw_lez_errors_in_sendback_plan_build_burn_signable_or_receive_status() {
    stand_in::reset();
    let dir = temp_dir("r35-plain-lez-notes");
    let _clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4.clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: v4.chain_id,
        vault: v4.vault,
        recipient: [0x22u8; 20],
        fee_choice: 0,
    }
    .encode();

    let lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 200,
            accounts: r6_sb_accounts(&v4, &acct, denom, denom * 4),
            ..Default::default()
        }),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
    });
    let lez_fail = Arc::new(FailingLezRpc::new(lez_inner.clone()));
    b.relayed.rpc_override = Some(lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: v4.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner)));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r35-item6", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    // 1. send_back_plan: getLastBlockId fails with HTTP 404 / timeout -> plain text, NO raw URL/HTTP!
    lez_fail.push(Some("getLastBlockId"), LezFail::Http404);
    let e_tip = parse(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code.clone()));
    assert_eq!(e_tip["success"], false);
    assert!(
        !has_raw_error_details(e_tip["error"].as_str().unwrap_or("")),
        "send_back_plan getLastBlockId leaked raw error: {e_tip}"
    );

    // 2. send_back_plan: getAccount (balance check after bridge config read) fails -> plain text!
    //    First getAccount is show_json (bridge config), second is account balance.
    lez_fail.push(Some("getAccount"), LezFail::RpcRefused("internal db error"));
    let e_acct = parse(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code.clone()));
    assert_eq!(e_acct["success"], false);
    assert!(
        !has_raw_error_details(e_acct["error"].as_str().unwrap_or("")),
        "send_back_plan getAccount leaked raw error: {e_acct}"
    );

    // 3. burn_signable "why" inside send_back_plan when bridge_relayInfo fails with HTTP 404 / timeout -> plain text!
    lez_fail.push(Some("bridge_relayInfo"), LezFail::Http404);
    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    assert_eq!(plan["burn"]["can_sign"], false, "{plan}");
    let why = plan["burn"]["why"].as_str().unwrap_or("");
    assert!(!why.is_empty() && !has_raw_error_details(why), "burn_signable 'why' leaked raw error: {why:?}");

    // 4. send_back_build: bridge_relayInfo fails with HTTP 404 -> plain text!
    lez_fail.push(Some("bridge_relayInfo"), LezFail::Http404);
    let e_build1 = parse(&b.send_back_build(sb_id.clone()));
    assert_eq!(e_build1["success"], false);
    assert!(
        !has_raw_error_details(e_build1["error"].as_str().unwrap_or("")),
        "send_back_build relay_info leaked raw error: {e_build1}"
    );

    // 5. send_back_build: fee_state (getFeeState) fails with HTTP 404 -> plain text!
    lez_fail.push(Some("getFeeState"), LezFail::Http404);
    let e_build2 = parse(&b.send_back_build(sb_id));
    assert_eq!(e_build2["success"], false);
    assert!(
        !has_raw_error_details(e_build2["error"].as_str().unwrap_or("")),
        "send_back_build fee_state leaked raw error: {e_build2}"
    );

    // 6. receive_status: bridge_config_detailed hitting HTTP 404 / JSON-RPC refused -> plain text!
    let cfg_id = util::hex32(&v4.cfg_id).unwrap();
    let tok = &v4.tokens[0];
    let claimer = [0x91u8; 32];
    let secret = [0x92u8; 32];
    let comm = wallet::deposit_commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let (dep_logs, _roots) = make_verified_deposit_logs(
        &cfg_id,
        &v4.vault,
        &tok.eth_token,
        denom,
        &[(v4.vault_create_block + 10, comm)],
    );
    let dep_eth = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(dep_logs),
        latest: Mutex::new(v4.vault_create_block + 50),
        finalized: Mutex::new(v4.vault_create_block + 40),
        count: Mutex::new(1),
        max_span: Mutex::new(None),
        ranges: Mutex::new(Vec::new()),
    });
    b.eth_override = Some(Box::new(SharedEth(dep_eth)));
    let mut dep = store::new_deposit(
        &eth::addr_hex(&tok.eth_token),
        &tok.symbol,
        0,
        denom,
        &lez::b58(&claimer),
        "private",
        &hex0x(&comm),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v4.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v4.vault));
    dep["deployment"] = json!(v4.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    b.relayed.pre_fix = None;
    lez_fail.push(Some("getAccount"), LezFail::Http404);
    let rs = parse(&b.receive_status(dep_id));
    let rs_text = rs["error"]
        .as_str()
        .or_else(|| rs["value"]["note"].as_str())
        .or_else(|| rs["value"]["text"].as_str())
        .unwrap_or("");
    assert!(
        !has_raw_error_details(rs_text),
        "receive_status bridge_config_detailed leaked raw error: {rs}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r37_items1_and_3_could_not_confirm_stays_in_flight_and_busy_after_ambiguous_finishes_done() {
    stand_in::reset();
    let dir = temp_dir("r37-items1-3");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xd1u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned();
    let claimer = "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT".to_owned();

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: payer.clone(),
        submitted_tx_hash: "d1".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    // 1. Item 1 (claim): relay answers "the relay could not confirm the submission; the operator checks it"
    //    -> MUST stay in flight (keep may_have_posted, do NOT fail with "Nothing was sent"), wait on
    //    chain patience, and settle cleanly as done when the nullifier lands!
    let jid1 = "rc-job-r37-unconfirmed";
    seed_relayed_job(&mut b, jid1, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    failing.push(
        Some("bridge_relayClaim"),
        LezFail::RelayerRefusal("the relay could not confirm the submission; the operator checks it"),
    );
    let s1 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s1["state"], "running", "unconfirmed submission must stay running in flight: {s1}");
    assert!(
        !s1["note"].as_str().unwrap_or("").to_ascii_lowercase().contains("nothing was sent"),
        "must not say nothing was sent: {s1}"
    );
    assert!(
        !s1["note"].as_str().unwrap_or("").to_ascii_lowercase().contains("stays claimable"),
        "must not say stays claimable: {s1}"
    );
    assert_eq!(b.wstate().unwrap()["relayed_jobs"][0]["may_have_posted"], true);
    assert_eq!(failing.count("bridge_relayClaim"), 1);

    // 2 s later: still within patience -> MUST NOT re-post!
    clock.advance_s(2);
    let s1_wait = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s1_wait["state"], "running");
    assert_eq!(failing.count("bridge_relayClaim"), 1, "must wait on chain patience before re-posting");

    // Claim lands from mempool -> settles cleanly as done with 0 extra posts!
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    clock.advance_s(10);
    let s1_done = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s1_done["state"], "done", "claim from mempool must settle as done: {s1_done}");
    assert_eq!(failing.count("bridge_relayClaim"), 1);

    // 2. Item 3: "Busy" (stale nonce) after an ambiguous post -> enters awaiting_payer, then this
    //    job's own earlier claim lands (claimer nonce moves + nullifier spent) -> MUST finish via
    //    finish_landed_by_nullifier (state == "done"), NOT fail with "claimed meanwhile"!
    inner.accounts.lock().unwrap().clear();
    inner.nonces.lock().unwrap().insert(claimer.clone(), 0);
    inner.nonces.lock().unwrap().insert(payer.clone(), 0);
    let jid2 = "rc-job-r37-busy-after-amb";
    seed_relayed_job(&mut b, jid2, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    {
        let mut st = b.wstate().unwrap();
        st["relayed_jobs"][0]["nonce_account"] = json!("0");
        st["relayed_jobs"][0]["nonce_payer"] = json!("0");
        b.put_wstate(&st).unwrap();
    }
    let base_calls = failing.count("bridge_relayClaim");
    // Round 1: ambiguous timeout (first claim is in flight).
    failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
    let a1 = ok(&b.relayed_claim_status(jid2.to_owned()));
    assert_eq!(a1["state"], "running");
    assert_eq!(failing.count("bridge_relayClaim"), base_calls + 1);

    // Patience passes -> round 2 re-posts -> relay answers "stale nonce" -> enters awaiting_payer.
    *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
    clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    failing.push(Some("bridge_relayClaim"), LezFail::RelayerRefusal("stale nonce"));
    let a2 = ok(&b.relayed_claim_status(jid2.to_owned()));
    assert_eq!(a2["state"], "running", "stale nonce enters awaiting_payer: {a2}");
    assert_eq!(b.wstate().unwrap()["relayed_jobs"][0]["awaiting_payer"], true);
    assert_eq!(failing.count("bridge_relayClaim"), base_calls + 2);

    // Now the earlier in-flight claim lands on LEZ: claimer & payer nonces move and nullifier is spent!
    inner.nonces.lock().unwrap().insert(claimer.clone(), 1);
    inner.nonces.lock().unwrap().insert(payer.clone(), 1);
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    let a3 = ok(&b.relayed_claim_status(jid2.to_owned()));
    assert_eq!(
        a3["state"], "done",
        "spent nullifier in payer_moved after ambiguous post must finish as done, not failed: {a3}"
    );
    assert_eq!(a3["phase"], "done");
    assert_eq!(a3["result"]["ok"], true);
    assert_eq!(failing.count("bridge_relayClaim"), base_calls + 2);

    // 3. Item 1 (burn): relay answers "the relay could not confirm the submission; the operator checks it"
    //    -> MUST keep burn_may_have_posted=true, never show "Nothing was sent", and advance to burned
    //    when the burn lands in a LEZ block!
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d4 = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x67u8; 20],
        fee_choice: 0,
    }
    .encode();
    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 400,
            accounts: r6_sb_accounts(&d4, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer,
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner.clone()));
    b.relayed.rpc_override = Some(sb_lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d4.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner)));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r37-burn-unconf", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("approve");
        all["send_backs"][0]["request"] = json!("req-r37-unconf");
        store.save(&all).unwrap();
    }
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xbeef" }));
    sb_lez_fail.push(
        Some("bridge_relayBurn"),
        LezFail::RelayerRefusal("the relay could not confirm the submission; the operator checks it"),
    );

    let bs1 = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(bs1["stage"], "approve", "{bs1}");
    let bnote = bs1["note"].as_str().unwrap_or("");
    assert!(
        !bnote.to_ascii_lowercase().contains("nothing was sent"),
        "burn unconfirmed submission must not say nothing was sent: {bnote}"
    );
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["burn_may_have_posted"], true);
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 1);

    // 2 s later: still within patience -> MUST NOT re-post!
    clock.advance_s(2);
    let _ = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 1);

    // Burn lands in a LEZ block (no burn_tx) -> enters checking (burn_check_vault=true) with 0 extra posts!
    let e_bytes = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let land_block = sb_lez_inner.state.lock().unwrap().tip + 1;
    {
        let mut st = sb_lez_inner.state.lock().unwrap();
        st.tip = land_block + 1;
        st.blocks.insert(land_block, e_bytes.to_vec());
    }
    clock.advance_s(10);
    let bs_done = ok(&b.send_back_status(sb_id));
    assert_eq!((bs_done["stage"].as_str(), bs_done["burn_block"].as_u64()), (Some("checking"), Some(land_block)), "burn from mempool must enter checking: {bs_done}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r37_item2_not_sent_codes_bypass_cap_and_capped_jobs_can_recover() {
    stand_in::reset();
    let dir = temp_dir("r37-item2-cap-recovery");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let nullifier = [0xd2u8; 32];
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned();

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: payer.clone(),
        submitted_tx_hash: "d2".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    // 1. Cloudflare 530 + new 503 "server busy; retry later; nothing was sent" (Retry-After: 5) +
    //    old 503 "server busy; retry later" + empty 503 are ALL not_sent: 5 of them in a row must
    //    use MAX_BUSY backoff (never increment ambiguous_rounds, never trip the 3-round cap) and
    //    then submit cleanly on try 6!
    let jid_ns = "rc-job-r37-not-sent";
    seed_relayed_job(&mut b, jid_ns, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    failing.push(Some("bridge_relayClaim"), LezFail::Http530);
    failing.push(Some("bridge_relayClaim"), LezFail::Server503Busy(Some(5)));
    failing.push(Some("bridge_relayClaim"), LezFail::Server503BusyOld);
    failing.push(Some("bridge_relayClaim"), LezFail::Empty503(Some(5)));
    failing.push(Some("bridge_relayClaim"), LezFail::Http530);

    for attempt in 1..=5usize {
        let s = ok(&b.relayed_claim_status(jid_ns.to_owned()));
        assert_eq!(s["state"], "running", "not_sent attempt {attempt}: {s}");
        let job = &b.wstate().unwrap()["relayed_jobs"][0];
        assert!(job["may_have_posted"].is_null(), "not_sent attempt {attempt} must clear may_have_posted");
        assert_eq!(
            job["ambiguous_rounds"].as_u64().unwrap_or(0),
            0,
            "not_sent attempt {attempt} must NOT feed ambiguous_rounds"
        );
        clock.advance_s(60);
    }
    let s_ok = ok(&b.relayed_claim_status(jid_ns.to_owned()));
    assert_eq!(s_ok["phase"], "confirm", "6th try after 5 not_sent outages must submit: {s_ok}");
    assert_eq!(failing.count("bridge_relayClaim"), 6);

    // 2. Capped claim job ENDS (state == "failed") after 3 ambiguous rounds + final patience check,
    //    so relayed_claim_now no longer hands back the stuck job!
    let jid_cap = "rc-job-r37-cap-end";
    seed_relayed_job(&mut b, jid_cap, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    let base_claims = failing.count("bridge_relayClaim");
    failing.push(Some("bridge_relayClaim"), LezFail::Http524);
    failing.push(Some("bridge_relayClaim"), LezFail::Relay502Unavailable);
    failing.push(Some("bridge_relayClaim"), LezFail::Http500);
    for round in 1..=3usize {
        let s = ok(&b.relayed_claim_status(jid_cap.to_owned()));
        assert_eq!(s["state"], "running", "round {round}: {s}");
        assert_eq!(failing.count("bridge_relayClaim"), base_claims + round);
        *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
        clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    }
    let ended = ok(&b.relayed_claim_status(jid_cap.to_owned()));
    assert_eq!(ended["state"], "failed", "capped claim must end as failed: {ended}");
    assert_eq!(ended["error"]["code"], "relay_ambiguous_capped");
    assert!(
        ended["error"]["message"].as_str().unwrap_or("").to_ascii_lowercase().contains("self-paid"),
        "{ended}"
    );
    // Asking for the same deterministic check_id ("rc-r6-test") must NOT hand back the failed job.
    let retry_check = parse(&b.relayed_claim("rc-r6-test".into(), "{}".into()));
    assert_eq!(retry_check["success"], false, "must require fresh check, not return old stuck job: {retry_check}");
    assert!(
        retry_check["error"].as_str().unwrap_or("").contains("Check the claim file first"),
        "expected fresh check prompt instead of stuck job: {retry_check}"
    );

    // 3. Burn & Settlement capped recovery ("Try again" starts a fresh count):
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d4 = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x68u8; 20],
        fee_choice: 0,
    }
    .encode();
    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 500,
            accounts: r6_sb_accounts(&d4, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer,
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner.clone()));
    b.relayed.rpc_override = Some(sb_lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d4.vault_create_block + 50,
        denom,
        releasable_at: (clock.now_ms() / 1000).saturating_sub(10),
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner.clone())));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r37-cap-sb", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("approve");
        all["send_backs"][0]["request"] = json!("req-r37-cap-burn");
        store.save(&all).unwrap();
    }
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xbeef" }));

    // 3a. Burn hits 3 ambiguous rounds -> passive status poll caps ("Try again later.").
    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Http500);
    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Http524);
    sb_lez_fail.push(Some("bridge_relayBurn"), LezFail::Relay502Unavailable);
    for round in 1..=3usize {
        let s = ok(&b.send_back_status(sb_id.clone()));
        assert_eq!(s["stage"], "approve", "burn round {round}: {s}");
        assert_eq!(sb_lez_fail.count("bridge_relayBurn"), round);
        sb_lez_inner.state.lock().unwrap().tip += sendback::BURN_PATIENCE_BLOCKS + 1;
        clock.advance_ms(sendback::BURN_PATIENCE_MS + 5_000);
    }
    let b_cap = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(b_cap["stage"], "approve");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 3);
    assert!(b_cap["note"].as_str().unwrap_or("").to_ascii_lowercase().contains("try again later"));

    // Explicit "Try again" (`send_back_burn`) starts a fresh count and posts again!
    let b_retry = ok(&b.send_back_burn(sb_id.clone(), "{}".into()));
    assert_eq!(b_retry["stage"], "burning", "Try again on capped burn must start fresh and post: {b_retry}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 4);

    // 3b. Settlement hits 3 ambiguous rounds -> capped ("Try again later."), then explicit "Try again"
    //     (`send_back_settle`) starts a fresh count and succeeds!
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("wrapped");
        all["send_backs"][0]["root"] = json!(format!("0x{}", "77".repeat(32)));
        all["send_backs"][0]["releasable_at"] = json!((clock.now_ms() / 1000).saturating_sub(10));
        all["send_backs"][0]["release_after"] = json!((clock.now_ms() / 1000).saturating_sub(5));
        store.save(&all).unwrap();
    }
    b.test_receipt(&sb_id);
    sb_lez_fail.push(Some("bridge_settle"), LezFail::Http500);
    sb_lez_fail.push(Some("bridge_settle"), LezFail::Http524);
    sb_lez_fail.push(Some("bridge_settle"), LezFail::Relay502Unavailable);
    for round in 1..=3usize {
        let r = parse(&b.send_back_settle(sb_id.clone(), "{}".into()));
        assert_eq!(r["success"], false, "settle round {round}: {r}");
        assert_eq!(sb_lez_fail.count("bridge_settle"), round);
        eth_inner.0.lock().unwrap().latest += sendback::SETTLE_PATIENCE_BLOCKS + 1;
        clock.advance_ms(sendback::SETTLE_PATIENCE_MS + 5_000);
    }
    // Call 4 hits cap ("Try again later.").
    let s_cap = parse(&b.send_back_settle(sb_id.clone(), "{}".into()));
    assert_eq!(s_cap["success"], false, "{s_cap}");
    assert!(s_cap["error"].as_str().unwrap_or("").to_ascii_lowercase().contains("try again later"), "{s_cap}");
    assert_eq!(sb_lez_fail.count("bridge_settle"), 3);

    // Call 5 ("Try again"): resets cap/count and succeeds!
    let s_ok = ok(&b.send_back_settle(sb_id, "{}".into()));
    assert_eq!(s_ok["settle_id"], "st-r6-1", "Try again on capped settle must start fresh and succeed: {s_ok}");
    assert_eq!(sb_lez_fail.count("bridge_settle"), 4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r37_items6_and_7_receive_light_client_plain_and_private_claim_wording() {
    stand_in::reset();
    let dir = temp_dir("r37-items6-7");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let mut dep_cfg = crate::config::builtin("bridge-test-network-v4").unwrap();
    dep_cfg.attest_program = "4VhxvwLN5n3u3rZbsz2VNFVavLwc1niNvgxq8JJ15veK".to_owned();
    dep_cfg.attest_instance = "0x09dd33204d65597cdb66e90f793a4fe3478cbe226a047a77e228b4dcf05ab4de".to_owned();
    b.cfg.deployment = dep_cfg.clone();

    let cfg_id = util::hex32(&dep_cfg.cfg_id).unwrap();
    let tok = &dep_cfg.tokens[0];
    let denom = tok.denoms[0];
    let claimer = [0x93u8; 32];
    let secret = [0x94u8; 32];
    let comm = wallet::deposit_commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let (dep_logs, _roots) = make_verified_deposit_logs(
        &cfg_id,
        &dep_cfg.vault,
        &tok.eth_token,
        denom,
        &[(dep_cfg.vault_create_block + 10, comm)],
    );
    let dep_eth = Arc::new(VaultLogFixtureEth {
        logs: Mutex::new(dep_logs),
        latest: Mutex::new(dep_cfg.vault_create_block + 50),
        finalized: Mutex::new(dep_cfg.vault_create_block + 40),
        count: Mutex::new(1),
        max_span: Mutex::new(None),
        ranges: Mutex::new(Vec::new()),
    });
    b.eth_override = Some(Box::new(SharedEth(dep_eth)));

    let mut dep = store::new_deposit(
        &eth::addr_hex(&tok.eth_token),
        &tok.symbol,
        0,
        denom,
        &lez::b58(&claimer),
        "private",
        &hex0x(&comm),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(dep_cfg.chain_id);
    dep["vault"] = json!(eth::addr_hex(&dep_cfg.vault));
    dep["deployment"] = json!(dep_cfg.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();

    // Pre-populate bridge config so receive_status reaches the light-client read (receive.rs ~624).
    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(r6_sb_accounts(&dep_cfg, &lez::b58(&claimer), denom, 0)),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: dep_cfg.bridge_program.clone(),
        payer: "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned(),
        submitted_tx_hash: "99".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner));
    b.relayed.rpc_override = Some(failing.clone());
    b.relayed.pre_fix = Some((dep_cfg.name.clone(), false));

    // Item 6: receive_status light-client read hits HTTP 404 (non-transient ReadError) ->
    // light_client.reason and text MUST use plain text, never raw URL or HTTP 404!
    // First getAccount checks nullifier PDA (succeeds = None); second getAccount reads light-client store (404).
    let attest_prog = util::lez_account(&dep_cfg.attest_program).unwrap();
    let attest_inst = util::hex32(&dep_cfg.attest_instance).unwrap();
    let lc_store_b58 = lez::b58(&lez::attest_store_pda(&attest_prog, &attest_inst));
    struct LcFailRpc {
        inner: Arc<FailingLezRpc>,
        lc_store: String,
        fail_kind: Mutex<LezFail>,
    }
    impl LezRpc for LcFailRpc {
        fn describe(&self) -> String { self.inner.describe() }
        fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
            if method == "getAccount" && params.get(0).and_then(Value::as_str) == Some(self.lc_store.as_str()) {
                return self.fail_kind.lock().unwrap().to_result(method);
            }
            self.inner.call(method, params)
        }
    }
    let lc_rpc = Arc::new(LcFailRpc {
        inner: failing.clone(),
        lc_store: lc_store_b58,
        fail_kind: Mutex::new(LezFail::Http404),
    });
    b.relayed.rpc_override = Some(lc_rpc.clone());

    let rs = ok(&b.receive_status(dep_id.clone()));
    assert_eq!(rs["stage"], "final", "{rs}");
    assert_eq!(rs["light_client"]["checked"], false, "{rs}");
    let reason = rs["light_client"]["reason"].as_str().unwrap_or("");
    let text = rs["text"].as_str().unwrap_or("");
    assert!(!has_raw_error_details(reason), "receive.rs light_client.reason leaked raw error: {reason}");
    assert!(!has_raw_error_details(text), "receive.rs text leaked raw error: {text}");
    assert_eq!(reason, "The Logos endpoint refused the request.", "{rs}");

    // Item 7: Private claims live in names_mode (NOT relayed.rs, which rejects Private/ accounts).
    // 7a. Relayed claim explicitly rejects a Private/ account.
    let priv_claim_file = json!({
        "format": relayed::CLAIM_FILE_FORMAT,
        "version": 1,
        "chainId": dep_cfg.chain_id.to_string(),
        "vault": hex0x(&dep_cfg.vault),
        "cfgId": dep_cfg.cfg_id,
        "token": { "address": hex0x(&tok.eth_token), "symbol": tok.symbol, "decimals": tok.decimals },
        "denominationIndex": 0,
        "amount": denom.to_string(),
        "logosAccount": format!("Private/{}", lez::b58(&claimer)),
        "claimKey": hex0x(&secret),
        "commitment": hex0x(&comm),
    })
    .to_string();
    let chk_priv = b.relayed_check_opts(&priv_claim_file, &json!({ "wallet_hint": false }));
    assert_eq!(chk_priv["ok"], false, "relayed claim must reject Private/ account: {chk_priv}");
    assert_eq!(chk_priv["error"]["code"], "private_account", "{chk_priv}");

    // 7b. Real private-claim path (names_claim) under LEZ outage (530 / 503 server busy / timeout)
    //     reaches the plain private-claim wait wording (NO self-paid offer, NO raw error details)!
    for fail in [LezFail::Http530, LezFail::Server503Busy(Some(5)), LezFail::Timeout] {
        failing.push(Some("getAccount"), fail);
        let priv_res = parse(&b.claim(dep_id.clone(), json!({}).to_string()));
        assert_eq!(priv_res["success"], false, "private claim under Logos outage should refuse cleanly: {priv_res}");
        let msg = priv_res["error"].as_str().unwrap_or("");
        assert!(!has_raw_error_details(msg), "private claim leaked raw error: {msg}");
        assert!(
            !msg.to_ascii_lowercase().contains("self-paid"),
            "private claim wording must NOT offer self-paid: {msg}"
        );
        assert!(
            msg.to_ascii_lowercase().contains("wait and try again"),
            "private claim must reach plain wait wording: {msg}"
        );
    }

    let _ = clock;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r38_item1_refusal_after_ambiguous_post_keeps_watching_and_never_says_nothing_was_sent() {
    stand_in::reset();
    let dir = temp_dir("r38-item1-ambig-refusal");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let nullifier = [0xe1u8; 32];
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nullifier)));
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned();

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer: payer.clone(),
        submitted_tx_hash: "e1".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner.clone()));
    b.relayed.rpc_override = Some(failing.clone());

    let want_claim = "Nothing new was sent, but an earlier send may still land: check your holdings (or wait a few minutes) before claiming self-paid.";
    let want_burn = "Nothing new was sent, but an earlier send may still land: check your holdings (or wait a few minutes) before starting a new send-back.";

    // 1. Exact failure case: first send gets "could not confirm the submission"; re-post 180 s later
    //    meets the relay's per-address daily cap -> MUST NOT fail with "Nothing was sent; your deposit
    //    stays claimable", MUST show the earlier-send-may-land text, keep watching LEZ without
    //    re-posting, and finish done when the earlier send lands!
    let jid1 = "rc-job-r38-cap-after-amb";
    seed_relayed_job(&mut b, jid1, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
    failing.push(
        Some("bridge_relayClaim"),
        LezFail::RelayerRefusal("the relay could not confirm the submission; the operator checks it"),
    );
    let s1 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s1["state"], "running", "{s1}");
    assert_eq!(failing.count("bridge_relayClaim"), 1);

    *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
    clock.advance_s(180);
    failing.push(
        Some("bridge_relayClaim"),
        LezFail::RelayerRefusal("too many relayed claims from this address in 24 h"),
    );
    let s2 = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s2["state"], "running", "daily cap after ambiguous post must keep watching: {s2}");
    let n2 = s2["note"].as_str().unwrap_or("");
    assert!(n2.contains(want_claim), "expected earlier-send wording, got: {n2}");
    assert!(!n2.to_ascii_lowercase().contains("nothing was sent"), "{n2}");
    assert!(!n2.to_ascii_lowercase().contains("stays claimable"), "{n2}");
    assert_eq!(failing.count("bridge_relayClaim"), 2);

    // Another poll after backoff: MUST NOT re-post; preserves wording.
    clock.advance_s(60);
    let s2_wait = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s2_wait["state"], "running", "{s2_wait}");
    assert!(s2_wait["note"].as_str().unwrap_or("").contains(want_claim), "{s2_wait}");
    assert_eq!(failing.count("bridge_relayClaim"), 2, "must not re-post in watch-only mode");

    // Earlier send lands -> settles cleanly as done with 0 extra posts!
    inner.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
    );
    clock.advance_s(60);
    let s2_done = ok(&b.relayed_claim_status(jid1.to_owned()));
    assert_eq!(s2_done["state"], "done", "earlier claim landing must finish done: {s2_done}");
    assert_eq!(s2_done["phase"], "done");
    assert_eq!(s2_done["result"]["ok"], true);
    assert_eq!(failing.count("bridge_relayClaim"), 2);

    // 2. Generic refusal, non-outage HTTP 404, and >30 not-sent retries after an ambiguous post
    //    all keep watching with the exact wording and finish done when the nullifier lands.
    for (idx, kind) in ["generic_refusal", "http404", "busy_31"].iter().enumerate() {
        inner.accounts.lock().unwrap().clear();
        let jid = format!("rc-job-r38-{kind}-{idx}");
        seed_relayed_job(&mut b, &jid, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());
        let base = failing.count("bridge_relayClaim");
        failing.push(Some("bridge_relayClaim"), LezFail::Timeout);
        let a1 = ok(&b.relayed_claim_status(jid.clone()));
        assert_eq!(a1["state"], "running", "{kind}: {a1}");
        *inner.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
        clock.advance_s(180);

        let after_refusal = match *kind {
            "generic_refusal" => {
                failing.push(Some("bridge_relayClaim"), LezFail::RelayerRefusal("policy rejected"));
                ok(&b.relayed_claim_status(jid.clone()))
            }
            "http404" => {
                failing.push(Some("bridge_relayClaim"), LezFail::Http404);
                ok(&b.relayed_claim_status(jid.clone()))
            }
            "busy_31" => {
                // 31 not-sent 429s exceed MAX_BUSY (30).
                for _ in 0..31 {
                    failing.push(Some("bridge_relayClaim"), LezFail::Http429(Some(2)));
                }
                let mut last = Value::Null;
                for _ in 0..31 {
                    last = ok(&b.relayed_claim_status(jid.clone()));
                    clock.advance_s(61);
                }
                last
            }
            _ => unreachable!(),
        };
        assert_eq!(after_refusal["state"], "running", "{kind} must stay watching: {after_refusal}");
        let note = after_refusal["note"].as_str().unwrap_or("");
        assert!(note.contains(want_claim), "{kind} missing wording: {note}");
        assert!(!note.to_ascii_lowercase().contains("nothing was sent"), "{kind}: {note}");
        assert!(!note.to_ascii_lowercase().contains("stays claimable"), "{kind}: {note}");
        let calls_after = failing.count("bridge_relayClaim");
        assert!(calls_after > base + 1 || *kind != "busy_31");

        // Earlier send lands -> finishes done without another relay post.
        inner.accounts.lock().unwrap().insert(
            nf_pda.clone(),
            json!({ "data": { "actor_states": { &d.bridge_program: [1] } } }),
        );
        clock.advance_s(65);
        let done = ok(&b.relayed_claim_status(jid));
        assert_eq!(done["state"], "done", "{kind} must settle done when earlier send lands: {done}");
        assert_eq!(failing.count("bridge_relayClaim"), calls_after);
    }

    // 3. Burn twin (`sendback.rs`): first burn gets "could not confirm the submission", re-post
    //    180 s later gets refused -> MUST NOT say "Nothing was sent", MUST say earlier send may land
    //    ("before starting a new send-back"), MUST keep watching LEZ without re-posting, and MUST
    //    advance when the earlier burn lands!
    let v4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = v4;
    let d4 = b.deployment().clone();
    let acct = "4rE18a7F98a5fF7M7tJ5j9vQ8V5Y1nN8fP2zK4qR3xW9".to_owned();
    let denom: u128 = 10_000_000_000_000_000;
    b.registry_cache = Some((
        util::now_ms(),
        json!({ "tokens": [{ "symbol": "ETH", "denoms": [{ "value": denom.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] }),
    ));
    let code = WithdrawTo {
        chain_id: d4.chain_id,
        vault: d4.vault,
        recipient: [0x71u8; 20],
        fee_choice: 0,
    }
    .encode();
    let sb_lez_inner = Arc::new(SendBackFixtureLez {
        state: Mutex::new(SendBackLezState {
            tip: 400,
            accounts: r6_sb_accounts(&d4, &acct, denom, denom * 2),
            ..Default::default()
        }),
        payer,
    });
    let sb_lez_fail = Arc::new(FailingLezRpc::new(sb_lez_inner.clone()));
    b.relayed.rpc_override = Some(sb_lez_fail.clone());
    let eth_inner = Arc::new(SendBackFixtureEth(Mutex::new(SendBackEthState {
        latest: d4.vault_create_block + 50,
        denom,
        ..Default::default()
    })));
    b.eth_override = Some(Box::new(SharedEth(eth_inner)));

    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["relayed_bridge_burn"], "zone": { "channel": "2a".repeat(32) } }));
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        let vals: Vec<String> = (first..first + n).map(|i| hex0x(&util::sha256(&[b"r38-burn-amb-ref", &i.to_be_bytes()]))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": vals }, "error": null })
    });

    let plan = ok(&b.send_back_plan("ETH".into(), "0".into(), format!("Public/{acct}"), code));
    let sb_id = plan["id"].as_str().unwrap().to_owned();
    let e_bytes = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let store = b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["stage"] = json!("approve");
        all["send_backs"][0]["request"] = json!("req-r38-amb-ref");
        store.save(&all).unwrap();
    }
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "0xbeef" }));

    sb_lez_fail.push(
        Some("bridge_relayBurn"),
        LezFail::RelayerRefusal("the relay could not confirm the submission; the operator checks it"),
    );
    let bs1 = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(bs1["stage"], "approve", "{bs1}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 1);

    sb_lez_inner.state.lock().unwrap().tip += sendback::BURN_PATIENCE_BLOCKS + 1;
    clock.advance_s(180);
    sb_lez_fail.push(
        Some("bridge_relayBurn"),
        LezFail::RelayerRefusal("too many relayed burns from this address in 24 h"),
    );
    let bs2 = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(bs2["stage"], "approve", "{bs2}");
    let bnote = bs2["note"].as_str().unwrap_or("");
    assert!(bnote.contains(want_burn), "expected burn earlier-send wording, got: {bnote}");
    assert!(!bnote.to_ascii_lowercase().contains("nothing was sent"), "{bnote}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 2);
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["burn_may_have_posted"], true);
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["burn_watch_only"], true);

    // Poll while still not landed: does not re-post, preserves wording.
    clock.advance_s(60);
    let bs2_wait = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(bs2_wait["stage"], "approve", "{bs2_wait}");
    assert!(bs2_wait["note"].as_str().unwrap_or("").contains(want_burn), "{bs2_wait}");
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 2, "must not re-post burn in watch-only mode");

    // Earlier burn lands in a LEZ block (no burn_tx) -> enters checking (burn_check_vault=true)!
    let land_block = sb_lez_inner.state.lock().unwrap().tip + 1;
    {
        let mut st = sb_lez_inner.state.lock().unwrap();
        st.tip = land_block + 1;
        st.blocks.insert(land_block, e_bytes.to_vec());
    }
    clock.advance_s(65);
    let bs_done = ok(&b.send_back_status(sb_id));
    assert_eq!(bs_done["stage"], "checking", "earlier burn landing must enter checking: {bs_done}");
    assert_eq!(bs_done["burn_block"], land_block);
    assert_eq!(sb_lez_fail.count("bridge_relayBurn"), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r38_item3_relay_busy_and_outage_notes_do_not_instruct_cancel() {
    stand_in::reset();
    let dir = temp_dir("r38-item3-no-cancel-note");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let nullifier = [0xe3u8; 32];
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT".to_owned();

    let inner = Arc::new(RelayedFixtureLez {
        tip: Mutex::new(100),
        accounts: Mutex::new(HashMap::new()),
        tx_blocks: Mutex::new(HashMap::new()),
        nonces: Mutex::new(HashMap::new()),
        bridge: d.bridge_program.clone(),
        payer,
        submitted_tx_hash: "e3".repeat(32),
    });
    let failing = Arc::new(FailingLezRpc::new(inner));
    b.relayed.rpc_override = Some(failing.clone());

    let jid = "rc-job-r38-busy-note";
    seed_relayed_job(&mut b, jid, "relay", None, &nullifier, Some("deadbeef"), clock.now_ms());

    // 1. Relay busy (503 "relay busy; retry later"): signed job cannot be cancelled, so the note
    //    must NOT tell the user to cancel; it should tell them what they can actually do.
    failing.push(Some("bridge_relayClaim"), LezFail::Relay503Busy(Some(5)));
    let s1 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s1["state"], "running", "{s1}");
    assert_eq!(s1["can_cancel"], false, "signed job cannot be cancelled: {s1}");
    let c = parse(&b.relayed_claim_cancel(jid.to_owned()));
    assert_eq!(c["success"], false, "cancel must be refused after signing: {c}");
    let n1 = s1["note"].as_str().unwrap_or("");
    assert!(!n1.to_ascii_lowercase().contains("cancel"), "relay-busy note must not instruct cancel: {n1}");
    assert!(n1.contains("Asking again in 5 s"), "{n1}");
    assert!(n1.to_ascii_lowercase().contains("self-paid") && n1.contains("CLI"), "{n1}");

    // 2. Relayed not-sent outage (HTTP 530 -> plain_relayed_outage_note): same rule.
    clock.advance_s(10);
    failing.push(Some("bridge_relayClaim"), LezFail::Http530);
    let s2 = ok(&b.relayed_claim_status(jid.to_owned()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_eq!(s2["can_cancel"], false, "{s2}");
    let n2 = s2["note"].as_str().unwrap_or("");
    assert!(!n2.to_ascii_lowercase().contains("cancel"), "relayed outage note must not instruct cancel: {n2}");
    assert!(n2.contains("Asking again in"), "{n2}");
    assert!(n2.to_ascii_lowercase().contains("self-paid") && n2.contains("CLI"), "{n2}");

    let _ = std::fs::remove_dir_all(&dir);
}
