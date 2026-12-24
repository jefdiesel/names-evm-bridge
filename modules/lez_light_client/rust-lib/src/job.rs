// SPDX-License-Identifier: MIT OR Apache-2.0
//! The follower job: `lc-follower` as a job inside this module. The follower's engine (vendored
//! `lc_follower`: `engine.rs`, `plan.rs`, `status.rs`) makes every decision. The module gives it
//! a Chain and a Beacon over `lez_core` and `beacon_api_module` and the submitter of `send.rs`.
//!
//! Threads (the unload rules measured on the test machine, LC-MODULE-PLAN.md):
//! - a method only reads and changes [`Shared`] under a short lock and returns. `lc_start`,
//!   `lc_plan` and `lc_run_once` start a detached thread (its handle is dropped, never joined);
//! - no lock is held across a module call: a job thread copies what it needs out of [`Shared`],
//!   calls `lez_core` / `beacon_api_module` (each call with its own timeout, `host.rs`), and locks
//!   again only to store the result;
//! - [`shutdown`] (unload) sets the stop flags and waits at most 2 s, in 25 ms slices, for the job
//!   threads to end; it never joins. The host fails calls in flight at once.
//!
//! Files, in the module instance's persistence folder (`context().instance_persistence_path`):
//! `job-config.json`, `status.json` (the engine's, written by each engine cycle), `follower.log`
//! (one JSON object per line, as on stderr), `jobs/` (the engine's period jobs), `committees/`,
//! `tmp/`, `lock`. Files are mode 600 and folders 700 (the config names the wallet's paths). The
//! old methods' files stay where they were (`data_dir()`).
//!
//! The wallet password comes only from `wallet.password_file` (mode 600 or stricter), is read on
//! the job thread just before `lez_core.open`, and goes nowhere else: no setting, log, status,
//! event or error carries it (errors from `open` are scrubbed of it).

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use lc_follower::codec::{self, Store};
use lc_follower::engine::{Beacon, Chain, Clock, Follower, Ids, Next};
use lc_follower::plan::{self, AlarmHours, Decision, Policy};
use lc_follower::status::{self, Log, Status};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::beacon::{BeaconCalls, ModuleBeacon};
use crate::lez::{LezChain, LezCore, PublicTx};
use crate::send::{self, ModuleSubmitter, Step};

/// How long [`shutdown`] waits for the job threads, and its poll slice.
pub const UNLOAD_WAIT: Duration = Duration::from_millis(2000);
const UNLOAD_SLICE: Duration = Duration::from_millis(25);
/// The loop's sleep slice between cycles (a stop is answered within it).
const SLEEP_SLICE: Duration = Duration::from_millis(250);

// ── config ──────────────────────────────────────────────────────────────────────────────────

/// The wallet `lez_core` opens for the job (`open(config_path, storage_path, password,
/// force_rpc = true)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wallet {
    pub config_path: String,
    pub storage_path: String,
    /// A file holding the password (mode 600 or stricter). None: an empty password.
    #[serde(default)]
    pub password_file: Option<PathBuf>,
}

/// `lc_configure`'s JSON: the follower's config (`lc_follower::config::Config`) without the CLI's
/// fields, with the same defaults and checks, plus the wallet, the finality depth and dry-run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    /// The attestation program (base58).
    pub program: String,
    /// The instance id (0x + 64 hex).
    pub instance: String,
    /// The public account of the opened wallet that signs and pays (`Public/<id>` or `<id>`).
    pub operator: String,
    pub wallet: Wallet,
    /// Ethereum's side of the finality depth. `finalized` only: the program accepts only a
    /// header the sync committee signed as finalized (Casper FFG), so there is no shallower or
    /// deeper Ethereum setting to give.
    #[serde(default = "finalized")]
    pub eth_finality: String,
    /// LEZ's side of the finality depth: blocks to wait after a transaction is included before
    /// its result is read back and counted.
    #[serde(default)]
    pub lez_confirmations: u64,
    /// Simulate only (the default): `lc_run_once` verifies and dry-runs the planned step;
    /// `lc_start` refuses.
    #[serde(default = "yes")]
    pub dry_run: bool,
    /// beacon_api_module's chain (default: the instance's `evm_chain_id`; must equal it).
    #[serde(default)]
    pub chain_id: Option<u64>,
    /// `lc_request`'s whole failover deadline.
    #[serde(default = "d20000")]
    pub beacon_deadline_ms: u64,
    /// `send_generic_public_transaction`'s `fee_params_json` (an object; none: the wallet's).
    #[serde(default)]
    pub fee_params: Option<Value>,
    /// `poll_transaction_status` calls (2 s apart) before an unseen transaction is a failure.
    #[serde(default = "d60")]
    pub inclusion_polls: u32,
    #[serde(default = "d60u")]
    pub poll_s: u64,
    #[serde(default = "d1800")]
    pub finality_interval_s: u64,
    #[serde(default = "d300")]
    pub max_defer_s: u64,
    #[serde(default = "floor")]
    pub balance_floor: String,
    #[serde(default = "d3600")]
    pub ws_margin_s: u64,
    #[serde(default = "d470")]
    pub min_signers: u16,
    #[serde(default = "d21600")]
    pub period_margin_s: u64,
    #[serde(default = "d96")]
    pub alarm_warn_h: u64,
    #[serde(default = "d48")]
    pub alarm_page_h: u64,
    #[serde(default = "d18")]
    pub alarm_emergency_h: u64,
    #[serde(default = "d6")]
    pub alarm_stop_h: u64,
}

fn finalized() -> String {
    "finalized".into()
}
fn yes() -> bool {
    true
}
fn d20000() -> u64 {
    20_000
}
fn d60() -> u32 {
    60
}
fn d60u() -> u64 {
    60
}
fn d1800() -> u64 {
    1800
}
fn d300() -> u64 {
    300
}
fn floor() -> String {
    "400000000".into()
}
fn d3600() -> u64 {
    3600
}
fn d470() -> u16 {
    470
}
fn d21600() -> u64 {
    21_600
}
fn d96() -> u64 {
    96
}
fn d48() -> u64 {
    48
}
fn d18() -> u64 {
    18
}
fn d6() -> u64 {
    6
}

fn has_password_key(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.iter().any(|(k, v)| matches!(k.to_ascii_lowercase().as_str(), "password" | "wallet_password" | "pass" | "passphrase") || has_password_key(v)),
        Value::Array(a) => a.iter().any(has_password_key),
        _ => false,
    }
}

impl JobConfig {
    /// Parses and checks `lc_configure`'s JSON. The errors never repeat a value.
    pub fn parse(text: &str) -> Result<Self, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("lc_configure: not JSON ({e})"))?;
        if has_password_key(&v) {
            return Err("lc_configure: a password is never a setting; put it in a file (mode 600) and give wallet.password_file".into());
        }
        let c: JobConfig = serde_json::from_value(v).map_err(|e| format!("lc_configure: {e}"))?;
        c.validate()?;
        Ok(c)
    }

    /// `lc_follower::config::Config::validate`'s rules for the fields kept, and the new ones.
    pub fn validate(&self) -> Result<(), String> {
        if self.poll_s < lc_follower::config::MIN_POLL_S {
            return Err(format!("poll_s {} is under {}: the follower never polls faster", self.poll_s, lc_follower::config::MIN_POLL_S));
        }
        if self.min_signers > 512 {
            return Err(format!("min_signers {}: a sync committee has 512 members", self.min_signers));
        }
        if !(self.alarm_warn_h >= self.alarm_page_h && self.alarm_page_h >= self.alarm_emergency_h && self.alarm_emergency_h >= self.alarm_stop_h) {
            return Err("alarm_*_h: warn >= page >= emergency >= stop".into());
        }
        self.balance_floor.parse::<u128>().map_err(|e| format!("balance_floor: {e}"))?;
        codec::account_id(&self.program).map_err(|e| format!("program: {e}"))?;
        codec::account_id(&self.operator).map_err(|e| format!("operator: {e}"))?;
        codec::word(&self.instance).map_err(|e| format!("instance: {e}"))?;
        if self.eth_finality != "finalized" {
            return Err("eth_finality: only \"finalized\" (the program takes only a header the sync committee signed as finalized); LEZ's depth is lez_confirmations".into());
        }
        if self.lez_confirmations > 1000 {
            return Err("lez_confirmations: at most 1000 blocks".into());
        }
        if !(1000..=600_000).contains(&self.beacon_deadline_ms) {
            return Err("beacon_deadline_ms: 1000 to 600000".into());
        }
        if !(1..=1800).contains(&self.inclusion_polls) {
            return Err("inclusion_polls: 1 to 1800".into());
        }
        if self.fee_params.as_ref().is_some_and(|f| !f.is_object()) {
            return Err("fee_params: a JSON object (gas_limit, max_fee, tip, headroom_blocks, …)".into());
        }
        if self.wallet.config_path.trim().is_empty() || self.wallet.storage_path.trim().is_empty() {
            return Err("wallet: config_path and storage_path".into());
        }
        if let Some(p) = &self.wallet.password_file {
            password_file_mode(p)?;
        }
        Ok(())
    }

    fn policy(&self) -> Policy {
        Policy {
            finality_interval_s: self.finality_interval_s,
            balance_floor: self.balance_floor.parse().unwrap_or(u128::MAX),
            ws_margin_s: self.ws_margin_s,
            min_signers: self.min_signers,
            period_margin_s: self.period_margin_s,
            alarm_hours: AlarmHours { warn: self.alarm_warn_h, page: self.alarm_page_h, emergency: self.alarm_emergency_h, stop: self.alarm_stop_h },
        }
    }

    fn ids(&self) -> Ids {
        Ids { program: codec::account_id(&self.program).unwrap_or_default(), instance: codec::word(&self.instance).unwrap_or_default(), operator: codec::account_id(&self.operator).unwrap_or_default() }
    }
}

fn password_file_mode(p: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(p).map_err(|e| format!("wallet.password_file {}: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(format!("wallet.password_file {}: mode {:o}; make it 600 (only the owner may read a password file)", p.display(), mode & 0o777));
        }
    }
    if !meta.is_file() {
        return Err(format!("wallet.password_file {}: not a file", p.display()));
    }
    Ok(())
}

fn read_password(p: &Path) -> Result<String, String> {
    password_file_mode(p)?;
    let t = std::fs::read_to_string(p).map_err(|e| format!("wallet.password_file {}: {}", p.display(), e.kind()))?;
    Ok(t.trim_end_matches(['\r', '\n']).to_owned())
}

// ── the runtime: what the job calls ─────────────────────────────────────────────────────────

/// The events the module emits (`lc_state`, `lc_step`, `lc_alarm`).
pub trait Events: Send + Sync {
    fn state(&self, state: &str);
    fn step(&self, json: &str);
    fn alarm(&self, level: &str, message: &str);
}

/// The generated emitters.
pub struct HostEvents;
impl Events for HostEvents {
    fn state(&self, state: &str) {
        crate::emit_lc_state(state);
    }
    fn step(&self, json: &str) {
        crate::emit_lc_step(json);
    }
    fn alarm(&self, level: &str, message: &str) {
        crate::emit_lc_alarm(level, message);
    }
}

/// `Arc<dyn LezCore>` as a `LezCore`.
#[derive(Clone)]
pub struct DynLez(pub Arc<dyn LezCore>);
impl LezCore for DynLez {
    fn get_account_public(&self, id_hex: &str) -> Result<String, String> {
        self.0.get_account_public(id_hex)
    }
    fn get_balance(&self, id_hex: &str, is_public: bool) -> Result<String, String> {
        self.0.get_balance(id_hex, is_public)
    }
    fn current_block_height(&self) -> Result<i64, String> {
        self.0.current_block_height()
    }
    fn open(&self, config_path: &str, storage_path: &str, password: &str) -> Result<i64, String> {
        self.0.open(config_path, storage_path, password)
    }
    fn send_generic_public_transaction(&self, tx: &PublicTx, dry_run: bool) -> Result<String, String> {
        self.0.send_generic_public_transaction(tx, dry_run)
    }
    fn poll_transaction_status(&self, tx_hash: &str) -> Result<bool, String> {
        self.0.poll_transaction_status(tx_hash)
    }
    fn list_accounts(&self) -> Result<Value, String> {
        self.0.list_accounts()
    }
}

/// `Arc<dyn BeaconCalls>` as a `BeaconCalls`.
#[derive(Clone)]
pub struct DynBeacon(pub Arc<dyn BeaconCalls>);
impl BeaconCalls for DynBeacon {
    fn lc_request(&self, chain_id: u64, endpoint: &str, params_json: &str, deadline_ms: u64) -> Result<String, String> {
        self.0.lc_request(chain_id, endpoint, params_json, deadline_ms)
    }
    fn init_defaults(&self) -> Result<String, String> {
        self.0.init_defaults()
    }
    fn config_status(&self) -> Result<String, String> {
        self.0.config_status()
    }
}

/// What a job runs against: the two modules, the events, its folder, a pause and a clock (both
/// stand-ins in tests).
#[derive(Clone)]
pub struct Runtime {
    pub lez: Arc<dyn LezCore>,
    pub beacon: Arc<dyn BeaconCalls>,
    pub events: Arc<dyn Events>,
    pub dir: PathBuf,
    pub pause: fn(Duration),
    pub now_ms: fn() -> u64,
}

impl Runtime {
    /// The host's: lez_core, beacon_api_module, the generated events, the instance's persistence
    /// folder (else `data_dir()/follower-job` when the host gave none).
    pub fn host() -> Self {
        let dir = crate::context().map(|c| c.instance_persistence_path).filter(|p| !p.trim().is_empty()).map_or_else(|| crate::data_dir().join("follower-job"), PathBuf::from);
        Self { lez: Arc::new(crate::host::HostLez), beacon: Arc::new(crate::host::HostBeacon), events: Arc::new(HostEvents), dir, pause: std::thread::sleep, now_ms: status::now_ms }
    }
}

struct JobClock(fn() -> u64);
impl Clock for JobClock {
    fn now_ms(&self) -> u64 {
        (self.0)()
    }
}

// ── shared state ────────────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Shared {
    config: Option<JobConfig>,
    state: String,
    detail: Option<String>,
    /// The loop's stop flag while its thread lives.
    loop_stop: Option<Arc<AtomicBool>>,
    /// The one-shot running (`plan` or `run_once`), its run id and stop flag.
    oneshot: Option<(&'static str, u64, Arc<AtomicBool>)>,
    last_plan: Option<Value>,
    last_run: Option<Value>,
    last_step: Option<Value>,
    last_alarm: Option<Value>,
    last_error: Option<String>,
    cycles: u64,
}

pub struct Job {
    rt: Runtime,
    shared: Mutex<Shared>,
    unloading: AtomicBool,
    alive: AtomicUsize,
    seq: AtomicU64,
}

/// Counts a job thread for [`Job::shutdown`] while it lives (also when it panics).
struct Alive(Arc<Job>);
impl Alive {
    fn new(job: &Arc<Job>) -> Self {
        job.alive.fetch_add(1, Ordering::SeqCst);
        Self(job.clone())
    }
}
impl Drop for Alive {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let mut s = self.0.lock();
            s.state = "failed".into();
            s.detail = Some("the job thread panicked; lc_start again".into());
            s.loop_stop = None;
            s.oneshot = None;
        }
        self.0.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A folder of the job's (created if needed), mode 700: its files name the wallet's paths.
fn private_dir(p: &Path) -> Result<(), String> {
    std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(())
}

/// A file of the job's, mode 600 (also when it was there before with another mode).
pub(crate) fn private_write(p: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    f.write_all(bytes).map_err(|e| format!("{}: {e}", p.display()))
}

fn now_utc(rt: &Runtime) -> String {
    status::utc((rt.now_ms)())
}

impl Job {
    pub fn new(rt: Runtime) -> Arc<Self> {
        let config = std::fs::read_to_string(rt.dir.join("job-config.json")).ok().and_then(|t| JobConfig::parse(&t).ok());
        let state = if config.is_some() { "configured" } else { "unconfigured" };
        Arc::new(Self { rt, shared: Mutex::new(Shared { config, state: state.into(), ..Shared::default() }), unloading: AtomicBool::new(false), alive: AtomicUsize::new(0), seq: AtomicU64::new(0) })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn dir(&self) -> &Path {
        &self.rt.dir
    }

    /// Threads alive (tests, and `shutdown`).
    pub fn alive(&self) -> usize {
        self.alive.load(Ordering::SeqCst)
    }

    fn set_state(&self, state: &str, detail: Option<String>) {
        {
            let mut s = self.lock();
            s.state = state.into();
            s.detail.clone_from(&detail);
        }
        self.rt.events.state(state);
        self.record(&json!({"ts": now_utc(&self.rt), "level": "info", "event": "job_state", "state": state, "detail": detail}));
    }

    /// One log entry: stderr, `follower.log`, `lc_step`; alarms and stops also `lc_alarm`.
    fn record(&self, entry: &Value) {
        let line = entry.to_string();
        eprintln!("{line}");
        let _ = private_dir(&self.rt.dir);
        let mut o = std::fs::OpenOptions::new();
        o.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        if let Ok(mut f) = o.open(self.rt.dir.join("follower.log")) {
            let _ = writeln!(f, "{line}");
        }
        self.rt.events.step(&line);
        let event = entry["event"].as_str().unwrap_or("");
        let why = || {
            entry["why"].as_str().map_or_else(|| format!("{} {}", entry["step"].as_str().unwrap_or(""), entry["tx"].as_str().map(|t| format!("tx {t}")).unwrap_or_default()).trim().to_owned(), str::to_owned)
        };
        let alarm = match event {
            "alarm" => Some((entry["level"].as_str().unwrap_or("warn").to_owned(), format!("weak-subjectivity alarm: {} h left (store slot {})", entry["hours_left"].as_str().unwrap_or("?"), entry["store_slot"]))),
            "stop" | "period_wait" if entry["level"] == "error" => Some(("error".to_owned(), why())),
            "over_cap" | "reverted" | "backoff" | "dropped" => Some(("warn".to_owned(), format!("{event}: {}", why()))),
            _ => None,
        };
        let mut s = self.lock();
        s.last_step = Some(entry.clone());
        if let Some((level, message)) = alarm {
            s.last_alarm = Some(json!({"level": level, "message": message, "ts": entry["ts"]}));
            drop(s);
            self.rt.events.alarm(&level, &message);
        }
    }

    fn drain(&self, sink: &Arc<Mutex<Vec<Value>>>) {
        let entries: Vec<Value> = std::mem::take(&mut *sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        for e in &entries {
            self.record(e);
        }
    }

    // ── methods ──

    pub fn configure(&self, text: &str) -> Result<Value, String> {
        let c = JobConfig::parse(text)?;
        {
            let s = self.lock();
            if s.loop_stop.is_some() {
                return Err("the follower job is running: lc_stop it first, then lc_configure".into());
            }
        }
        private_dir(&self.rt.dir)?;
        private_write(&self.rt.dir.join("job-config.json"), serde_json::to_string_pretty(&c).unwrap_or_default().as_bytes())?;
        let view = serde_json::to_value(&c).unwrap_or(Value::Null);
        self.lock().config = Some(c);
        self.set_state("configured", None);
        Ok(json!({"configured": view, "dir": self.rt.dir.display().to_string()}))
    }

    pub fn start(self: &Arc<Self>) -> Result<Value, String> {
        if self.unloading.load(Ordering::SeqCst) {
            return Err("the module is unloading".into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut s = self.lock();
            let c = s.config.as_ref().ok_or("no configuration: lc_configure first")?;
            if c.dry_run {
                return Err("dry_run is on: lc_run_once simulates the next step; lc_configure with \"dry_run\": false to send".into());
            }
            if s.loop_stop.is_some() {
                return Err(format!("the follower job is already {}", s.state));
            }
            if let Some((kind, id, _)) = &s.oneshot {
                return Err(format!("busy: lc_{kind} run {id} is in progress; start when it is done"));
            }
            s.loop_stop = Some(stop.clone());
        }
        self.set_state("starting", None);
        let job = self.clone();
        let alive = Alive::new(self);
        std::thread::Builder::new()
            .name("lez_lc_follower".into())
            .spawn(move || {
                let _alive = alive;
                job.run_loop(&stop);
            })
            .map_err(|e| {
                self.lock().loop_stop = None;
                format!("could not start the job thread: {e}")
            })?;
        Ok(json!({"started": true}))
    }

    /// Stops the loop and any one-shot run (both finish the step in progress and end).
    pub fn stop(&self) -> Result<Value, String> {
        let (flag, one) = {
            let s = self.lock();
            (s.loop_stop.clone(), s.oneshot.as_ref().map(|(kind, id, f)| (*kind, *id, f.clone())))
        };
        let run = one.map(|(kind, id, f)| {
            f.store(true, Ordering::SeqCst);
            format!("lc_{kind} run {id}")
        });
        match flag {
            Some(f) => {
                f.store(true, Ordering::SeqCst);
                self.set_state("stopping", Some("finishing the step in progress".into()));
                Ok(json!({"stopping": true, "run": run}))
            }
            None if run.is_some() => Ok(json!({"stopping": true, "run": run})),
            None => Ok(json!({"stopping": false, "state": self.lock().state.clone()})),
        }
    }

    pub fn status(&self) -> Result<Value, String> {
        let engine = std::fs::read_to_string(self.rt.dir.join("status.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let s = self.lock();
        Ok(json!({
            "state": s.state, "detail": s.detail, "running": s.loop_stop.is_some(),
            "oneshot": s.oneshot.as_ref().map(|(k, id, _)| json!({"kind": k, "run_id": id})),
            "config": s.config.as_ref().map(|c| serde_json::to_value(c).unwrap_or(Value::Null)),
            "last_plan": s.last_plan, "last_run": s.last_run, "last_step": s.last_step, "last_alarm": s.last_alarm,
            "last_error": s.last_error, "cycles": s.cycles,
            "engine": engine, "dir": self.rt.dir.display().to_string(),
        }))
    }

    pub fn plan(self: &Arc<Self>) -> Result<Value, String> {
        self.oneshot("plan")
    }

    pub fn run_once(self: &Arc<Self>) -> Result<Value, String> {
        self.oneshot("run_once")
    }

    fn oneshot(self: &Arc<Self>, kind: &'static str) -> Result<Value, String> {
        if self.unloading.load(Ordering::SeqCst) {
            return Err("the module is unloading".into());
        }
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let stop = Arc::new(AtomicBool::new(false));
        let cfg = {
            let mut s = self.lock();
            let c = s.config.clone().ok_or("no configuration: lc_configure first")?;
            if let Some((k, i, _)) = &s.oneshot {
                return Err(format!("busy: lc_{k} run {i} is in progress"));
            }
            if kind == "run_once" && !c.dry_run && s.loop_stop.is_some() {
                return Err("the follower job is running (it sends); lc_run_once sends only while it is stopped".into());
            }
            s.oneshot = Some((kind, id, stop.clone()));
            c
        };
        let job = self.clone();
        let alive = Alive::new(self);
        std::thread::Builder::new()
            .name(format!("lez_lc_{kind}"))
            .spawn(move || {
                let _alive = alive;
                let out = if kind == "plan" { job.run_plan(&cfg, &stop) } else { job.run_one(&cfg, &stop) };
                let entry = match &out {
                    Ok(v) => json!({"ts": now_utc(&job.rt), "level": "info", "event": kind, "run_id": id, "result": v}),
                    Err(e) => json!({"ts": now_utc(&job.rt), "level": "warn", "event": kind, "run_id": id, "error": e}),
                };
                job.record(&entry);
                let mut s = job.lock();
                let v = json!({"run_id": id, "at": now_utc(&job.rt), "result": out.as_ref().ok(), "error": out.as_ref().err()});
                if kind == "plan" {
                    s.last_plan = Some(v);
                } else {
                    s.last_run = Some(v);
                }
                if let Err(e) = &out {
                    s.last_error = Some(e.clone());
                }
                s.oneshot = None;
            })
            .map_err(|e| {
                self.lock().oneshot = None;
                format!("could not start the {kind} thread: {e}")
            })?;
        Ok(json!({"started": true, "run_id": id, "kind": kind}))
    }

    /// The unload path: every stop flag, then at most [`UNLOAD_WAIT`] for the threads to end.
    pub fn shutdown(&self) {
        self.unloading.store(true, Ordering::SeqCst);
        {
            let s = self.lock();
            if let Some(f) = &s.loop_stop {
                f.store(true, Ordering::SeqCst);
            }
            if let Some((_, _, f)) = &s.oneshot {
                f.store(true, Ordering::SeqCst);
            }
        }
        let t0 = std::time::Instant::now();
        while self.alive() > 0 && t0.elapsed() < UNLOAD_WAIT {
            std::thread::sleep(UNLOAD_SLICE);
        }
    }

    // ── job threads (no lock of `shared` is held across any call below) ──

    fn parts(&self, cfg: &JobConfig, chain_id: u64, stop: &Arc<AtomicBool>, log: &Log) -> (LezChain<DynLez>, ModuleBeacon<DynBeacon>, ModuleSubmitter<DynLez, DynBeacon>) {
        let ids = cfg.ids();
        let chain = || LezChain { lez: Arc::new(DynLez(self.rt.lez.clone())), program: ids.program, instance: ids.instance };
        let beacon = || ModuleBeacon { calls: DynBeacon(self.rt.beacon.clone()), chain_id, deadline_ms: cfg.beacon_deadline_ms };
        let sub = ModuleSubmitter {
            chain: chain(),
            beacon: beacon(),
            operator: ids.operator,
            committees: self.rt.dir.join("committees"),
            fee_params_json: cfg.fee_params.as_ref().map(Value::to_string).unwrap_or_default(),
            dry_run: cfg.dry_run,
            confirmations: cfg.lez_confirmations,
            poll_tries: cfg.inclusion_polls,
            stop: stop.clone(),
            log: log.clone(),
            pause: self.rt.pause,
        };
        (chain(), beacon(), sub)
    }

    /// The wallet (skipped when lez_core already has one open), the instance, the beacon chain.
    fn prepare(&self, cfg: &JobConfig, log: &Log) -> Result<(eth_attest_core::InstanceConfig, eth_attest_core::LcSummary, u64), String> {
        for d in ["", "jobs", "committees", "tmp"] {
            private_dir(&self.rt.dir.join(d))?;
        }
        ensure_wallet(self.rt.lez.as_ref(), &cfg.wallet, log)?;
        let ids = cfg.ids();
        let chain = LezChain { lez: Arc::new(DynLez(self.rt.lez.clone())), program: ids.program, instance: ids.instance };
        let (config, store) = send::read_instance(&chain).map_err(|f| f.what)?;
        let chain_id = match cfg.chain_id {
            Some(c) if c != config.evm_chain_id => return Err(format!("chain_id {c} is not the instance's chain {}", config.evm_chain_id)),
            Some(c) => c,
            None => config.evm_chain_id,
        };
        let beacon = ModuleBeacon { calls: DynBeacon(self.rt.beacon.clone()), chain_id, deadline_ms: cfg.beacon_deadline_ms };
        let entry = beacon.ensure_chain().map_err(|f| f.what)?;
        log.event("info", "beacon_chain", &[("chain_id", chain_id.into()), ("providers", entry["providers"].clone()), ("enabled", entry["enabled"].clone())]);
        Ok((config, store, chain_id))
    }

    fn fixed(&self, cfg: &JobConfig, config: &eth_attest_core::InstanceConfig, chain_id: u64) -> Value {
        json!({
            "program": cfg.program, "instance": format!("0x{}", codec::hex(&cfg.ids().instance)), "operator": codec::b58(&cfg.ids().operator),
            "chain_id": chain_id, "checkpoint": format!("0x{}", codec::hex(&config.checkpoint)), "min_participants": config.min_participants,
            "ethereum_source": format!("beacon_api_module (chain {chain_id})"), "lez": "lez_core (module)", "poll_s": cfg.poll_s,
            "finality_interval_s": cfg.finality_interval_s, "max_defer_s": cfg.max_defer_s, "min_signers": cfg.min_signers, "period_margin_s": cfg.period_margin_s,
            "eth_finality": cfg.eth_finality, "lez_confirmations": cfg.lez_confirmations, "dry_run": cfg.dry_run,
        })
    }

    fn run_loop(self: &Arc<Self>, stop: &Arc<AtomicBool>) {
        let out = self.run_loop_inner(stop);
        let (state, detail) = match &out {
            Ok(why) => ("stopped", why.clone()),
            Err(e) => ("failed", e.clone()),
        };
        {
            let mut s = self.lock();
            s.loop_stop = None;
            if let Err(e) = &out {
                s.last_error = Some(e.clone());
            }
        }
        if let Err(e) = &out {
            self.rt.events.alarm("error", e);
        }
        self.set_state(state, Some(detail));
    }

    fn run_loop_inner(self: &Arc<Self>, stop: &Arc<AtomicBool>) -> Result<String, String> {
        let cfg = self.lock().config.clone().ok_or("no configuration")?;
        let sink = Arc::new(Mutex::new(Vec::new()));
        let log = Log { sink: Some(sink.clone()) };
        let prepared = self.prepare(&cfg, &log);
        self.drain(&sink);
        let (config, _, chain_id) = prepared?;
        let _lock = take_lock(&self.rt.dir)?;
        let (chain, beacon, sub) = self.parts(&cfg, chain_id, stop, &log);
        let st = Status::new(Some(self.rt.dir.join("status.json")), self.fixed(&cfg, &config, chain_id));
        let mut f = Follower::new(cfg.ids(), chain, beacon, sub, JobClock(self.rt.now_ms), cfg.policy(), cfg.max_defer_s, cfg.poll_s, self.rt.dir.join("jobs"), st.clone(), log.clone());
        self.set_state("running", None);
        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            st.heartbeat((self.rt.now_ms)());
            let next = f.cycle();
            self.lock().cycles += 1;
            self.drain(&sink);
            let until = match next {
                Next::Stop(why) => {
                    st.set_state("stopped", Some(&why));
                    return Ok(format!("the engine stopped: {why}"));
                }
                Next::At(t) => t,
            };
            while (self.rt.now_ms)() < until && !stop.load(Ordering::SeqCst) {
                st.heartbeat((self.rt.now_ms)());
                (self.rt.pause)(SLEEP_SLICE.min(Duration::from_millis(until.saturating_sub((self.rt.now_ms)()).max(1))));
            }
        }
        let why = if self.unloading.load(Ordering::SeqCst) { "the module is unloading" } else { "stopped by lc_stop" };
        st.set_state("stopped", Some(why));
        Ok(format!("{why}; the chain holds all state, lc_start again any time"))
    }

    /// The follower's `check` (main.rs) through the modules: the same reads, `plan::decide`,
    /// `period_gate` and `alarm_level`. Sends nothing.
    fn plan_value(&self, cfg: &JobConfig, stop: &Arc<AtomicBool>, log: &Log) -> Result<(Value, Decision, u64), String> {
        let (config, _, chain_id) = self.prepare(cfg, log)?;
        let (chain, beacon, _) = self.parts(cfg, chain_id, stop, log);
        let ids = cfg.ids();
        let raw_config = codec::InstanceConfig::decode(&borsh::to_vec(&config).map_err(|e| e.to_string())?)?;
        let policy = cfg.policy();
        let store = chain.state(&codec::store_address(&ids.program, &ids.instance), &ids.program).map_err(|f| f.what)?.and_then(|b| Store::decode(&b).ok());
        let eth = beacon.finality();
        let bal = chain.balance(&ids.operator);
        // the same balance through get_balance (public): a cross-check of the account parse
        let bal2 = chain.balance_by_get_balance(&ids.operator);
        // sends need the operator's key in the opened wallet (checked again before each send)
        let key = send::check_signer(chain.lez.as_ref(), &ids.operator);
        let now = (self.rt.now_ms)();
        let decision = match (&store, &eth, &bal) {
            (Some(s), Ok(e), Ok(b)) => plan::decide(s, &raw_config, *e, *b, now, &policy),
            _ => Decision::Idle { why: "cannot decide: a read failed".into(), until_ms: None },
        };
        let gate = store.as_ref().map(|s| {
            let p = s.period();
            let best = beacon.best_update_signers(p).ok().flatten();
            let capped = std::fs::read_to_string(self.rt.dir.join("jobs").join(format!("capped-p{p}"))).ok().and_then(|t| t.trim().parse().ok());
            json!({"period": p, "best_update_signers": best, "capped_at": capped, "gate": format!("{:?}", plan::period_gate(p, best, capped, now, &raw_config, &policy))})
        });
        let alarm = store.as_ref().and_then(|s| raw_config.ws_deadline_ms(s.slot)).map(|d| {
            let h = (i128::from(d) - i128::from(now)) as f64 / 3_600_000.0;
            json!({"level": plan::alarm_level(h, &policy.alarm_hours), "hours_left": (h * 10.0).round() / 10.0})
        });
        let open_jobs = std::fs::read_to_string(self.rt.dir.join("jobs/open-jobs")).unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).count();
        let v = json!({
            "source": beacon.describe(),
            "store_slot": store.as_ref().map(|s| s.slot), "store_period": store.as_ref().map(Store::period),
            "next_committee_known": store.as_ref().map(|s| s.next_committee.is_some()),
            "ethereum": eth.as_ref().map(|e| json!({"finalized_slot": e.finalized_slot, "signature_slot": e.signature_slot})).map_err(|e| e.what.clone()).ok(),
            "ethereum_error": eth.as_ref().err().map(|e| e.what.clone()),
            "balance": bal.as_ref().map(|b| b.to_string()).ok(),
            "balance_check": match (&bal, &bal2) {
                (Ok(a), Ok(b)) if a == b => json!("get_balance agrees"),
                (Ok(_), Ok(b)) => json!(format!("get_balance answers {b}: not the account's native balance")),
                (_, Err(e)) => json!(format!("get_balance: {}", e.what)),
                (Err(_), Ok(b)) => json!(format!("get_balance answers {b}; the account read failed")),
            },
            "operator_key": match &key {
                Ok(()) => json!("held by the opened wallet"),
                Err(e) => json!(e),
            },
            "ws_deadline": store.as_ref().and_then(|s| raw_config.ws_deadline_ms(s.slot)).map(status::utc),
            "decision": format!("{decision:?}"),
            "period_gate": gate, "alarm": alarm, "open_jobs": open_jobs,
        });
        if let Some(a) = &alarm {
            if a["level"] != "ok" {
                log.event(a["level"].as_str().unwrap_or("warn"), "alarm", &[("hours_left", a["hours_left"].to_string().into()), ("store_slot", store.as_ref().map(|s| s.slot).into())]);
            }
        }
        Ok((v, decision, chain_id))
    }

    fn run_plan(&self, cfg: &JobConfig, stop: &Arc<AtomicBool>) -> Result<Value, String> {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let log = Log { sink: Some(sink.clone()) };
        let out = self.plan_value(cfg, stop, &log).map(|(v, _, _)| v);
        self.drain(&sink);
        out
    }

    /// `dry_run` on: the plan, and the planned step verified natively and simulated (nothing
    /// sent, no engine state). Off: one engine cycle under the state lock.
    fn run_one(self: &Arc<Self>, cfg: &JobConfig, stop: &Arc<AtomicBool>) -> Result<Value, String> {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let log = Log { sink: Some(sink.clone()) };
        let out = if cfg.dry_run { self.simulate(cfg, stop, &log) } else { self.one_cycle(cfg, stop, &log, &sink) };
        self.drain(&sink);
        out
    }

    fn simulate(&self, cfg: &JobConfig, stop: &Arc<AtomicBool>, log: &Log) -> Result<Value, String> {
        let (plan_v, decision, chain_id) = self.plan_value(cfg, stop, log)?;
        let (_, _, sub) = self.parts(cfg, chain_id, stop, log);
        let simulation = match &decision {
            Decision::Do(plan::Step::Finality { .. }) => Some(sub.simulate(Step::Finality).map_err(|f| f.what)?),
            Decision::Do(plan::Step::Period { period }) => {
                if plan_v["period_gate"]["gate"].as_str().is_some_and(|g| g != "Go") && plan_v["period_gate"]["period"] == *period {
                    Some(json!({"outcome": "gated", "gate": plan_v["period_gate"]["gate"]}))
                } else {
                    let dir = self.rt.dir.join("tmp").join(format!("dry-run-{}", self.seq.load(Ordering::SeqCst)));
                    let r = sub.simulate(Step::Begin(&dir)).map_err(|f| f.what);
                    let _ = std::fs::remove_dir_all(&dir);
                    Some(r?)
                }
            }
            _ => None,
        };
        Ok(json!({"mode": "dry_run", "plan": plan_v, "simulation": simulation}))
    }

    fn one_cycle(self: &Arc<Self>, cfg: &JobConfig, stop: &Arc<AtomicBool>, log: &Log, sink: &Arc<Mutex<Vec<Value>>>) -> Result<Value, String> {
        let (config, _, chain_id) = self.prepare(cfg, log)?;
        let _lock = take_lock(&self.rt.dir)?;
        let (chain, beacon, sub) = self.parts(cfg, chain_id, stop, log);
        let st = Status::new(Some(self.rt.dir.join("status.json")), self.fixed(cfg, &config, chain_id));
        let mut f = Follower::new(cfg.ids(), chain, beacon, sub, JobClock(self.rt.now_ms), cfg.policy(), cfg.max_defer_s, cfg.poll_s, self.rt.dir.join("jobs"), st.clone(), log.clone());
        st.heartbeat((self.rt.now_ms)());
        let next = f.cycle();
        self.drain(sink);
        Ok(json!({"mode": "send", "next": match next { Next::At(t) => json!({"at": status::utc(t)}), Next::Stop(why) => json!({"stop": why}) }, "status": st.snapshot()}))
    }
}

/// `lez_core.open` unless a wallet is already open (block height above 0). The password is read
/// here, given to `open` only, and scrubbed from its error.
pub fn ensure_wallet(lez: &dyn LezCore, w: &Wallet, log: &Log) -> Result<(), String> {
    if let Ok(h) = lez.current_block_height() {
        if h > 0 {
            log.event("info", "wallet", &[("open", "a wallet is already open in lez_core; not opened again".into()), ("height", h.into())]);
            return Ok(());
        }
    }
    let password = match &w.password_file {
        Some(p) => read_password(p)?,
        None => String::new(),
    };
    let r = lez.open(&w.config_path, &w.storage_path, &password).map_err(|e| crate::host::without(&e, &password));
    drop(password);
    match r {
        Ok(0) => {}
        Ok(n) => return Err(format!("lez_core open answered {n}: the wallet did not open (its storage path or password); lez_core's own log line (in the daemon's log) has the reason")),
        Err(e) if e.contains("already open") => {}
        Err(e) => return Err(e),
    }
    match lez.current_block_height() {
        Ok(h) if h > 0 => {
            log.event("info", "wallet", &[("open", "opened".into()), ("height", h.into())]);
            Ok(())
        }
        Ok(_) => Err("lez_core opened the wallet but answers block height 0: the sequencer is not reachable".into()),
        Err(e) => Err(format!("after opening the wallet: {e}")),
    }
}

/// One job per state folder (`lock`, held while a loop or a sending run lives).
fn take_lock(dir: &Path) -> Result<std::fs::File, String> {
    let p = dir.join("lock");
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!("{} is held: the follower job (or another process on this folder) is running", p.display())),
        Err(std::fs::TryLockError::Error(e)) => Err(format!("{}: {e}", p.display())),
    }
}

// ── the module's one job ────────────────────────────────────────────────────────────────────

static GLOBAL: OnceLock<Arc<Job>> = OnceLock::new();

fn global() -> &'static Arc<Job> {
    GLOBAL.get_or_init(|| Job::new(Runtime::host()))
}

pub fn configure(json: &str) -> Result<Value, String> {
    global().configure(json)
}
pub fn start() -> Result<Value, String> {
    global().start()
}
pub fn stop() -> Result<Value, String> {
    global().stop()
}
pub fn status() -> Result<Value, String> {
    global().status()
}
pub fn run_once() -> Result<Value, String> {
    global().run_once()
}
pub fn plan() -> Result<Value, String> {
    global().plan()
}

/// The unload path (also from the scaffold's `about_to_unload_impl` when a call holds the
/// instance): stop flags, then at most 2 s for the job threads. A job never created is not
/// created here.
pub fn shutdown() {
    if let Some(j) = GLOBAL.get() {
        j.shutdown();
    }
}
