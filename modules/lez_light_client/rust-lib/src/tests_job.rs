// SPDX-License-Identifier: MIT OR Apache-2.0
//! The follower job (job.rs) with stand-ins for lez_core (an instance created from the saved
//! Sepolia bootstrap, a wallet to open) and beacon_api_module (the saved answers), at a fixed
//! clock just after the saved finality update: configure, plan, a dry run, the loop following
//! (period 1447 Begin and Finish through the engine), stop, unload, and no password anywhere.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eth_attest::check;
use eth_attest_core::{config_address, instance_id, job_address, store_address};
use lee_core::account::AccountId;
use serde_json::{json, Value};

use crate::beacon::BeaconCalls;
use crate::job::{Events, Job, Runtime};
use crate::lez::stand_in::Lez;
use crate::lez::NATIVE;
use crate::tests_send::{bytes, dry_ok, first_chunk, sent_ok, sepolia, temp, Beacon, TempDir, OPERATOR, PROGRAM};

const MARKER: &str = "pw-MARKER-7f3a9c";

/// Just after the saved finality update's signature slot (11861505 at Lodestar, 11861394 at
/// publicnode): genesis + slot × 12 s, plus a minute.
fn fixed_now() -> u64 {
    (1_655_733_600 + 11_861_505 * 12 + 60) * 1000
}

#[derive(Default)]
struct Capture {
    states: Mutex<Vec<String>>,
    steps: Mutex<Vec<String>>,
    alarms: Mutex<Vec<(String, String)>>,
}
impl Events for Capture {
    fn state(&self, state: &str) {
        self.states.lock().unwrap().push(state.into());
    }
    fn step(&self, json: &str) {
        self.steps.lock().unwrap().push(json.into());
    }
    fn alarm(&self, level: &str, message: &str) {
        self.alarms.lock().unwrap().push((level.into(), message.into()));
    }
}

/// beacon_api_module before anyone seeded Sepolia (and init_defaults seeds nothing for it).
struct Unseeded;
impl BeaconCalls for Unseeded {
    fn lc_request(&self, _: u64, _: &str, _: &str, _: u64) -> Result<String, String> {
        Ok(json!({"ok": false, "code": "unknown_chain", "error": "no beacon configuration for chain 11155111"}).to_string())
    }
    fn init_defaults(&self) -> Result<String, String> {
        Ok(json!({"ok": true, "applied": false, "seeded": {}}).to_string())
    }
    fn config_status(&self) -> Result<String, String> {
        Ok(json!({"ok": true, "state": "configured", "chains": [{"chainId": 1, "providers": 3, "enabled": 3}]}).to_string())
    }
}

struct World {
    job: Arc<Job>,
    lez: Arc<Lez>,
    events: Arc<Capture>,
    id: [u8; 32],
    dir: TempDir,
}

fn world(tag: &str, beacon: Arc<dyn BeaconCalls>) -> World {
    let program = AccountId::new(PROGRAM);
    let config = sepolia(342);
    let store = check::bootstrap(&program, &config, &bytes("bootstrap.ssz")).unwrap();
    let id = instance_id(&program, &config);
    let lez = Arc::new(Lez::default());
    *lez.no_wallet.lock().unwrap() = true; // lez_core starts with no wallet open
    *lez.height.lock().unwrap() = 100;
    lez.put(*config_address(&program, &id).value(), PROGRAM, borsh::to_vec(&config).unwrap());
    lez.put(*store_address(&program, &id).value(), PROGRAM, borsh::to_vec(&store).unwrap());
    lez.put(OPERATOR, NATIVE, 1_000_000_000_000u128.to_le_bytes().to_vec());
    let dir = temp(&format!("job-{tag}"));
    let events = Arc::new(Capture::default());
    let rt = Runtime { lez: lez.clone(), beacon, events: events.clone(), dir: dir.0.join("persist"), pause: std::thread::sleep, now_ms: fixed_now };
    World { job: Job::new(rt), lez, events, id, dir }
}

fn password_file(dir: &Path, mode: u32) -> std::path::PathBuf {
    let p = dir.join(format!("wallet-password-{mode:o}"));
    std::fs::write(&p, format!("{MARKER}\n")).unwrap();
    std::process::Command::new("chmod").arg(format!("{mode:o}")).arg(&p).status().unwrap();
    p
}

fn config(w: &World, extra: Value) -> String {
    let mut c = json!({
        "program": lc_follower::codec::b58(&PROGRAM),
        "instance": format!("0x{}", lc_follower::codec::hex(&w.id)),
        "operator": format!("Public/{}", lc_follower::codec::b58(&OPERATOR)),
        "wallet": {"config_path": "/w/wallet_config.json", "storage_path": "/w/storage.json", "password_file": password_file(&w.dir.0, 0o600)},
        "max_defer_s": 0,
    });
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    c.to_string()
}

fn wait(w: &World, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let t0 = Instant::now();
    loop {
        let s = w.job.status().unwrap();
        if ok(&s) {
            return s;
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "waited 60 s for {what}: {s:#}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// The marker is nowhere the job writes or answers.
fn no_password_anywhere(w: &World) {
    let mut texts = vec![w.job.status().unwrap().to_string()];
    for f in ["follower.log", "status.json", "job-config.json"] {
        texts.push(std::fs::read_to_string(w.job.dir().join(f)).unwrap_or_default());
    }
    texts.extend(w.events.steps.lock().unwrap().iter().cloned());
    texts.extend(w.events.states.lock().unwrap().iter().cloned());
    texts.extend(w.events.alarms.lock().unwrap().iter().map(|(l, m)| format!("{l} {m}")));
    for t in &texts {
        assert!(!t.contains(MARKER), "the password shows: {t}");
    }
}

#[test]
fn lc_configure_checks_every_field_and_never_takes_a_password() {
    let w = world("configure", Arc::new(Beacon::default()));
    let good = config(&w, json!({}));
    // a password in the settings, at any depth, is refused without repeating it
    let mut v: Value = serde_json::from_str(&good).unwrap();
    v["wallet"]["password"] = MARKER.into();
    let e = w.job.configure(&v.to_string()).unwrap_err();
    assert!(e.contains("password_file") && !e.contains(MARKER), "{e}");
    // a password file others can read
    let mut v: Value = serde_json::from_str(&good).unwrap();
    v["wallet"]["password_file"] = password_file(&w.dir.0, 0o644).display().to_string().into();
    assert!(w.job.configure(&v.to_string()).unwrap_err().contains("mode 644"));
    for (k, bad, why) in [
        ("poll_s", json!(5), "never polls faster"),
        ("eth_finality", json!("safe"), "only \"finalized\""),
        ("min_signers", json!(600), "512"),
        ("balance_floor", json!("lots"), "balance_floor"),
        ("operator", json!("nope"), "operator"),
        ("fee_params", json!("x"), "fee_params"),
        ("cli", json!("/bin/lez-bridge"), "unknown field"),
    ] {
        let mut v: Value = serde_json::from_str(&good).unwrap();
        v[k] = bad;
        let e = w.job.configure(&v.to_string()).unwrap_err();
        assert!(e.contains(why), "{k}: {e}");
    }
    let ok = w.job.configure(&good).unwrap();
    assert_eq!(ok["configured"]["dry_run"], true, "dry run unless asked");
    assert_eq!((ok["configured"]["min_signers"].as_u64(), ok["configured"]["period_margin_s"].as_u64()), (Some(470), Some(21_600)), "the engine's rules");
    assert_eq!(w.job.status().unwrap()["state"], "configured");
    // the settings name the wallet's paths: owner only
    assert_eq!((mode(w.job.dir()), mode(&w.job.dir().join("job-config.json"))), (0o700, 0o600));
    // a new instance of the module finds the settings in its folder
    let again = Job::new(Runtime { lez: w.lez.clone(), beacon: Arc::new(Beacon::default()), events: w.events.clone(), dir: w.job.dir().to_owned(), pause: std::thread::sleep, now_ms: fixed_now });
    assert_eq!(again.status().unwrap()["state"], "configured");
    // lc_start sends, so not while dry_run is on
    assert!(w.job.start().unwrap_err().contains("dry_run is on"));
    no_password_anywhere(&w);
}

#[test]
fn lc_plan_and_a_dry_lc_run_once_send_nothing() {
    let w = world("plan", Arc::new(Beacon::default()));
    w.job.configure(&config(&w, json!({}))).unwrap();
    let r = w.job.plan().unwrap();
    assert_eq!((r["started"].as_bool(), r["kind"].as_str()), (Some(true), Some("plan")));
    let s = wait(&w, "the plan", |s| !s["last_plan"].is_null());
    let p = &s["last_plan"]["result"];
    assert!(p["decision"].as_str().unwrap().contains("Period { period: 1447 }"), "{s:#}");
    assert_eq!((p["store_slot"].as_u64(), p["next_committee_known"].as_bool()), (Some(11_854_400), Some(false)));
    assert_eq!(p["period_gate"]["best_update_signers"], 478);
    assert_eq!(p["alarm"]["level"], "ok");
    assert_eq!((p["balance"].as_str(), p["balance_check"].as_str()), (Some("1000000000000"), Some("get_balance agrees")));
    assert_eq!(p["operator_key"], "held by the opened wallet");
    // the wallet was opened once, with the file's password, force_rpc by HostLez
    for d in ["", "jobs", "committees", "tmp"] {
        assert_eq!(mode(&w.job.dir().join(d)), 0o700, "{d}");
    }
    assert_eq!(mode(&w.job.dir().join("follower.log")), 0o600);
    // lc_plan runs no engine cycle: no status.json until lc_start (or a sending lc_run_once)
    assert!(!w.job.dir().join("status.json").exists());
    let opened = w.lez.opened.lock().unwrap().clone();
    assert_eq!(opened, vec![("/w/wallet_config.json".to_owned(), "/w/storage.json".to_owned(), MARKER.to_owned())]);

    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    w.job.run_once().unwrap();
    let s = wait(&w, "the dry run", |s| !s["last_run"].is_null());
    let sim = &s["last_run"]["result"]["simulation"];
    assert_eq!((sim["outcome"].as_str(), sim["step"].as_str()), (Some("would_apply"), Some("period begin")), "{s:#}");
    // the run log shows the native check before the dry run
    let steps = w.events.steps.lock().unwrap().clone();
    let at = |ev: &str| steps.iter().position(|l| serde_json::from_str::<Value>(l).unwrap()["event"] == ev);
    let v: Value = serde_json::from_str(&steps[at("verified").expect("a verified step")]).unwrap();
    assert_eq!((v["kind"].as_str(), v["committee_period"].as_u64(), v["signers"].as_u64()), (Some("period begin"), Some(1447), Some(478)), "{v}");
    assert!(at("verified") < at("run_once"));
    assert!(w.lez.sent.lock().unwrap().iter().all(|(_, dry)| *dry), "a dry run only");
    assert_eq!(w.lez.opened.lock().unwrap().len(), 1, "the open wallet is not opened again");
    let steps = w.events.steps.lock().unwrap().clone();
    assert!(steps.iter().any(|l| l.contains("\"event\":\"plan\"")) && steps.iter().any(|l| l.contains("\"event\":\"run_once\"")));
    // the same lines are in follower.log, one JSON object each
    let log = std::fs::read_to_string(w.job.dir().join("follower.log")).unwrap();
    assert!(log.lines().all(|l| serde_json::from_str::<Value>(l).is_ok()) && log.lines().count() >= steps.len());
    no_password_anywhere(&w);
}

/// lez_core as the program would answer, one inclusion after another: the period-1447 Begin
/// opens its job on the store, the Finish moves the store (next committee known) and marks the
/// job done, the close empties the job, the finality update moves the store to slot 11861312.
/// Returns the stores after the Finish and after the finality update.
fn chain_applies(w: &World) -> (eth_attest_core::LcSummary, eth_attest_core::LcSummary) {
    let program = AccountId::new(PROGRAM);
    let config = sepolia(342);
    let store = check::bootstrap(&program, &config, &bytes("bootstrap.ssz")).unwrap();
    let job = check::period_begin(&program, &config, &store, &first_chunk(&bytes("updates_1447.ssz"))).unwrap();
    let jid = eth_attest_core::job_id(&job.prev, &job.update_digest);
    let job_pda = *job_address(&program, &jid).value();
    let store_pda = *store_address(&program, &w.id).value();
    let after_period = job.next.clone();
    let update = bytes("finality_update.ssz");
    let committee = bytes("bootstrap.ssz")[496..496 + 24_624].to_vec();
    let keys = eth_attest::public::key_witnesses(&committee, &eth_attest::public::update_bits(&update, false).unwrap()).unwrap();
    let after_finality = check::finality_public(&program, &config, &after_period, &committee, &keys, &update).unwrap().next;
    let n = Arc::new(AtomicUsize::new(0));
    let (store_bytes, p_bytes, f_bytes) = (borsh::to_vec(&store).unwrap(), borsh::to_vec(&after_period).unwrap(), borsh::to_vec(&after_finality).unwrap());
    *w.lez.on_include.lock().unwrap() = Some(Box::new(move |a| match n.fetch_add(1, Ordering::SeqCst) {
        0 => {
            let mut open = vec![0u8];
            open.extend(&store_bytes);
            a.insert(job_pda, crate::lez::Account { nonce: 0, states: vec![(PROGRAM, open)] });
        }
        1 => {
            a.get_mut(&store_pda).unwrap().states = vec![(PROGRAM, p_bytes.clone())];
            a.get_mut(&job_pda).unwrap().states = vec![(PROGRAM, vec![1])];
        }
        2 => a.get_mut(&job_pda).unwrap().states = vec![(PROGRAM, Vec::new())],
        3 => a.get_mut(&store_pda).unwrap().states = vec![(PROGRAM, f_bytes.clone())],
        _ => {}
    }));
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    *w.lez.included.lock().unwrap() = true;
    (after_period, after_finality)
}

#[test]
fn lc_start_follows_through_the_engine_and_lc_stop_stops_it() {
    let w = world("loop", Arc::new(Beacon::default()));
    w.job.configure(&config(&w, json!({"dry_run": false}))).unwrap();
    let (_, next) = chain_applies(&w);
    assert_eq!(w.job.start().unwrap()["started"], true);
    assert!(w.job.start().unwrap_err().contains("already"));
    assert!(w.job.run_once().unwrap_err().contains("running"), "no second sender beside the loop");
    let store_pda = *store_address(&AccountId::new(PROGRAM), &w.id).value();
    let t0 = Instant::now();
    while w.lez.accounts.lock().unwrap()[&store_pda].states[0].1 != borsh::to_vec(&next).unwrap() {
        assert!(t0.elapsed() < Duration::from_secs(60), "the store did not move: {:#}", w.job.status().unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
    // the engine's order: period Begin, Finish, the job's close, then the finality update; each
    // send dry-run first, then sent as simulated
    let s = wait(&w, "up to date", |s| s["engine"]["detail"].as_str().is_some_and(|d| d.starts_with("up to date")));
    assert_eq!((s["running"].as_bool(), s["state"].as_str()), (Some(true), Some("running")), "{s:#}");
    let sent = w.lez.sent.lock().unwrap().clone();
    assert_eq!(sent.iter().map(|(_, d)| *d).collect::<Vec<_>>(), [true, false].repeat(4));
    assert!(sent.chunks(2).all(|p| p[0].0 == p[1].0));
    let steps: Vec<String> = w.events.steps.lock().unwrap().iter().filter(|l| l.contains("\"event\":\"submitted\"")).map(|l| serde_json::from_str::<Value>(l).unwrap()["step"].as_str().unwrap().to_owned()).collect();
    assert_eq!(steps, ["period begin", "period finish", "close", "finality"]);
    assert!(s["engine"]["state"].is_string(), "the engine's status.json: {s:#}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(w.job.dir().join("status.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(w.job.configure(&config(&w, json!({}))).unwrap_err().contains("lc_stop it first"));
    // the stop: answered at once, done within the loop's sleep slice
    let t = Instant::now();
    assert_eq!(w.job.stop().unwrap()["stopping"], true);
    assert!(t.elapsed() < Duration::from_millis(200));
    let s = wait(&w, "the stop", |s| s["state"] == "stopped");
    assert_eq!(s["running"], false);
    assert!(s["detail"].as_str().unwrap().contains("stopped by lc_stop"));
    let t = Instant::now();
    while w.job.alive() > 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let states = w.events.states.lock().unwrap().clone();
    for want in ["starting", "running", "stopping", "stopped"] {
        assert!(states.iter().any(|s| s == want), "{want} in {states:?}");
    }
    // the lock is released: a new start takes it again
    assert!(w.job.start().is_ok());
    w.job.stop().unwrap();
    wait(&w, "the second stop", |s| s["state"] == "stopped");
    no_password_anywhere(&w);
}

#[test]
fn a_wallet_without_the_operators_key_sends_nothing_and_says_so() {
    let w = world("nokey", Arc::new(Beacon::default()));
    *w.lez.wallet_accounts.lock().unwrap() = Some(json!([]));
    w.job.configure(&config(&w, json!({}))).unwrap();
    w.job.plan().unwrap();
    let s = wait(&w, "the plan", |s| !s["last_plan"].is_null());
    let key = s["last_plan"]["result"]["operator_key"].as_str().unwrap().to_owned();
    assert!(key.starts_with("the opened wallet has no key for Public/") && key.contains("open the wallet that holds the operator account"), "{key}");
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    w.job.run_once().unwrap();
    let s = wait(&w, "the dry run", |s| !s["last_run"].is_null());
    assert_eq!(s["last_run"]["error"], key.as_str(), "{s:#}");
    assert!(w.lez.sent.lock().unwrap().is_empty(), "not even a dry run");
}

#[test]
fn a_sending_lc_run_once_runs_one_engine_cycle_then_lc_start_takes_the_lock() {
    let w = world("runonce", Arc::new(Beacon::default()));
    w.job.configure(&config(&w, json!({"dry_run": false}))).unwrap();
    chain_applies(&w);
    assert_eq!(w.job.run_once().unwrap()["kind"], "run_once");
    let s = wait(&w, "the run", |s| !s["last_run"].is_null());
    let r = &s["last_run"]["result"];
    assert_eq!(r["mode"], "send", "{s:#}");
    assert!(r["status"]["state"].is_string() && r["next"].is_object(), "{s:#}");
    let sent = w.lez.sent.lock().unwrap().clone();
    assert!(!sent.is_empty() && sent.len().is_multiple_of(2), "{sent:?}");
    assert!(sent.chunks(2).all(|p| p[0].1 && !p[1].1 && p[0].0 == p[1].0), "each send dry-run first, then sent as simulated");
    assert_eq!(s["cycles"], 0, "cycles counts the loop's");
    assert_eq!(mode(&w.job.dir().join("status.json")), 0o600);
    // the run let go of the state folder's lock: the loop takes it
    w.job.start().unwrap();
    wait(&w, "running", |s| s["state"] == "running");
    w.job.stop().unwrap();
    wait(&w, "stopped", |s| s["state"] == "stopped");
    no_password_anywhere(&w);
}

#[test]
fn lc_stop_also_stops_a_one_shot_run() {
    let w = world("stoponce", Arc::new(Beacon::default()));
    w.job.configure(&config(&w, json!({"dry_run": false, "inclusion_polls": 1800}))).unwrap();
    // sent but never seen included: the run polls until it is stopped
    *w.lez.dry_answer.lock().unwrap() = dry_ok();
    *w.lez.real_answer.lock().unwrap() = sent_ok();
    w.job.run_once().unwrap();
    let t0 = Instant::now();
    while !w.lez.sent.lock().unwrap().iter().any(|(_, dry)| !*dry) {
        assert!(t0.elapsed() < Duration::from_secs(30), "no send: {:#}", w.job.status().unwrap());
        std::thread::sleep(Duration::from_millis(10));
    }
    let r = w.job.stop().unwrap();
    assert_eq!((r["stopping"].as_bool(), r["run"].as_str()), (Some(true), Some("lc_run_once run 1")), "{r}");
    let s = wait(&w, "the stopped run", |s| !s["last_run"].is_null() && s["oneshot"].is_null());
    assert_eq!(w.job.alive(), 0, "{s:#}");
    // nothing more was sent after the stop
    assert_eq!(w.lez.sent.lock().unwrap().iter().filter(|(_, dry)| !*dry).count(), 1);
}

#[test]
fn unload_stops_the_job_within_two_seconds_without_a_join() {
    let w = world("unload", Arc::new(Beacon::default()));
    w.job.configure(&config(&w, json!({"dry_run": false}))).unwrap();
    chain_applies(&w);
    w.job.start().unwrap();
    wait(&w, "running", |s| s["state"] == "running" && s["cycles"].as_u64() >= Some(1));
    let t = Instant::now();
    w.job.shutdown();
    assert!(t.elapsed() < crate::job::UNLOAD_WAIT + Duration::from_millis(500), "{:?}", t.elapsed());
    assert_eq!(w.job.alive(), 0, "the loop ended within the wait");
    assert!(w.job.start().unwrap_err().contains("unloading"));
    assert!(w.job.plan().unwrap_err().contains("unloading"));
    assert!(w.job.status().unwrap()["detail"].as_str().unwrap().contains("unloading"));
}

#[test]
fn a_beacon_module_without_the_chain_and_a_failed_open_are_plain_errors() {
    let w = world("unseeded", Arc::new(Unseeded));
    w.job.configure(&config(&w, json!({}))).unwrap();
    w.job.plan().unwrap();
    let s = wait(&w, "the plan", |s| !s["last_plan"].is_null());
    let e = s["last_plan"]["error"].as_str().unwrap();
    assert!(e.contains("no configuration for chain 11155111") && e.contains("add_provider"), "{e}");

    // an open that fails with an error repeating its arguments: the password is scrubbed
    let w = world("openfails", Arc::new(Beacon::default()));
    *w.lez.open_echo.lock().unwrap() = true;
    w.job.configure(&config(&w, json!({}))).unwrap();
    w.job.plan().unwrap();
    let s = wait(&w, "the plan", |s| !s["last_plan"].is_null());
    let e = s["last_plan"]["error"].as_str().unwrap();
    assert!(e.contains("wallet FFI error 3") && e.contains("<password>"), "{e}");
    no_password_anywhere(&w);
    // no wallet: nothing is read as absent, nothing sent
    assert!(w.lez.sent.lock().unwrap().is_empty());

    // no password file (an empty password): the error is left as it is
    let w = world("nopassword", Arc::new(Beacon::default()));
    *w.lez.open_echo.lock().unwrap() = true;
    let mut v: Value = serde_json::from_str(&config(&w, json!({}))).unwrap();
    v["wallet"].as_object_mut().unwrap().remove("password_file");
    w.job.configure(&v.to_string()).unwrap();
    w.job.plan().unwrap();
    let s = wait(&w, "the plan", |s| !s["last_plan"].is_null());
    assert_eq!(s["last_plan"]["error"], "wallet FFI error 3: open(/w/wallet_config.json, /w/storage.json, ) failed");
}
