//! Operator job runner, dependency/clock/event traits, and lifecycle control.
//!
//! Concurrency rule (proven by the U3 probe):
//! - A module method MUST NEVER wait for a thread that makes a dependency call (no `join`,
//!   no blocking channel receive, no condvar wait on a job thread).
//! - Job threads are detached; methods only mutate/read shared state.
//! - `run_once` executes the tick directly on the caller's thread.
//! - `about_to_unload` (`shutdown`) sets every stop flag and sleep-polls shared state for
//!   at most 2 s total before returning.

use crate::config::{
    is_known_job, JobConfig, OperatorConfig, JOB_CLAIM_RELAY, JOB_NOOP, JOB_OUTBOUND_PREP, JOB_OUTBOUND_WATCH, JOB_PROBE,
    KNOWN_JOBS,
};
use crate::ethinit::EthInit;
use crate::log::Logger;
use crate::outbound::gate::GateRpc;
use crate::outbound::node::{HttpL1, NodeGet};
use crate::outbound::prep::{self, PrepPosts};
use crate::outbound::watch::{self, TickResult, TickSource};
use crate::status::{
    format_rfc3339_ms, write_status_to_dir, JobError, JobState, JobStatus, LastStep,
    OperatorStatus,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEP_TIMEOUT_S: u64 = 8;
pub const UNLOAD_TIMEOUT_MS: u64 = 2_000;
const SLEEP_SLICE_MS: u64 = 50;
/// outbound_watch's folder under the persistence folder.
pub const WATCH_DIR: &str = "outbound_watch";
/// outbound_prep's folder under the persistence folder (the Python's `U`).
pub const PREP_DIR: &str = "outbound_prep";
/// claim_relay's folder under the persistence folder.
pub const RELAY_DIR: &str = "claim_relay";
const UNLOAD_POLL_SLICE_MS: u64 = 25;

/// External module dependencies used by operator jobs.
pub trait Deps: Send + Sync + 'static {
    fn eth_block(&self, chain_id: i64) -> Result<String, String>;
    fn lez_height(&self) -> Result<i64, String>;

    /// `eth_rpc_module.init_defaults()`: seeds the module's default chains (see [`crate::ethinit`]). Its envelope,
    /// `{ ok, applied, seeded }`.
    fn eth_init_defaults(&self) -> Result<String, String> {
        Ok(String::new())
    }

    /// `eth_rpc_module.raw_rpc(chain_id, method, params_json)` with a call timeout: the module's envelope.
    fn eth_raw_rpc(
        &self,
        _chain_id: i64,
        _method: &str,
        _params_json: &str,
        _timeout: Duration,
    ) -> Result<String, String> {
        Err("eth_rpc_module.raw_rpc is not available here".to_string())
    }

    /// One GET of the Logos blockchain node's HTTP API at `url` (`path` from `/`), parsed as JSON; gives up soon
    /// after `stop` is set.
    fn node_get(&self, _url: &str, _path: &str, _stop: &AtomicBool) -> Result<Value, String> {
        Err("no Logos blockchain node reader here".to_string())
    }

    /// `lez_core.open(config_path, storage_path, password, force_rpc = true)` (claim_relay: the payer's wallet).
    fn lez_open(&self, _config_path: &str, _storage_path: &str, _password: &str) -> Result<i64, String> {
        Err("lez_core.open is not available here".to_string())
    }

    /// `lez_core.get_account_public(account_id_hex)`: "" for an absent account and for any failure.
    fn lez_account(&self, _id_hex: &str) -> Result<String, String> {
        Err("lez_core.get_account_public is not available here".to_string())
    }

    /// `lez_core.get_balance(account_id_hex, is_public = true)`: decimal, "" on any failure.
    fn lez_balance(&self, _id_hex: &str) -> Result<String, String> {
        Err("lez_core.get_balance is not available here".to_string())
    }

    /// `lez_core.get_sequencer_addr()`: the open wallet's sequencer.
    fn lez_sequencer_addr(&self) -> Result<String, String> {
        Err("lez_core.get_sequencer_addr is not available here".to_string())
    }
}

/// claim_relay's `lez_core` calls through the operator's dependencies.
struct DepsLez(Arc<dyn Deps>);

impl crate::relay::chain::LezCore for DepsLez {
    fn open(&self, config_path: &str, storage_path: &str, password: &str) -> Result<i64, String> {
        self.0.lez_open(config_path, storage_path, password)
    }
    fn account(&self, id_hex: &str) -> Result<String, String> {
        self.0.lez_account(id_hex)
    }
    fn balance(&self, id_hex: &str) -> Result<String, String> {
        self.0.lez_balance(id_hex)
    }
    fn height(&self) -> Result<i64, String> {
        self.0.lez_height()
    }
    fn sequencer_addr(&self) -> Result<String, String> {
        self.0.lez_sequencer_addr()
    }
}

/// Wall clock and sleeping abstraction for deterministic tests.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> u64;
    fn sleep(&self, dur: Duration);
}

/// Real system clock backed by `SystemTime` and `std::thread::sleep`.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn sleep(&self, dur: Duration) {
        std::thread::sleep(dur);
    }
}

/// Event emission sink wired to the generated `emit_*` functions in `glue.rs`.
pub trait EventSink: Send + Sync + 'static {
    fn job_state(&self, job: &str, state: &str);
    fn step_done(&self, job: &str, detail: &str);
    fn alarm(&self, job: &str, level: &str, message: &str);
}

struct JobRuntime {
    status: JobStatus,
    active: bool,
    run_id: u64,
    stop_flag: Option<Arc<AtomicBool>>,
    /// A tick is running (the loop's or a detached `run_once`'s): one at a time.
    busy: bool,
    /// The stop flag of a detached `run_once` tick while it runs.
    oneshot_stop: Option<Arc<AtomicBool>>,
}

struct OperatorState {
    config: OperatorConfig,
    persistence_dir: Option<PathBuf>,
    next_run_id: u64,
    jobs: BTreeMap<String, JobRuntime>,
}

struct OperatorInner {
    deps: Arc<dyn Deps>,
    clock: Arc<dyn Clock>,
    events: Arc<dyn EventSink>,
    logger: Logger,
    /// `eth_rpc_module.init_defaults()` once per process, before the first eth call of any job.
    eth_init: EthInit,
    /// outbound_watch's pacing: between two gate calls, and between two node GETs.
    gate_pause_ms: AtomicU64,
    node_gap_ms: AtomicU64,
    /// Strict lock order: always acquire `io_lock` before `state`, never the reverse.
    io_lock: Mutex<()>,
    state: Mutex<OperatorState>,
    /// claim_relay's running relay (its listener and its state), held by the job's loop; taken only to clone it.
    relay: Mutex<Option<Arc<crate::relay::service::Service>>>,
}

pub struct Operator {
    inner: Arc<OperatorInner>,
}

struct TickOutcome {
    tick: u64,
    detail: Value,
    detail_json: String,
    error: Option<JobError>,
}

/// Guard on a detached job thread: if the thread panics before marking clean exit,
/// record `JobState::Error` and clear `active` so the job can be restarted.
struct PanicGuard {
    inner: Arc<OperatorInner>,
    job: String,
    run_id: u64,
    armed: bool,
}

impl PanicGuard {
    fn new(inner: Arc<OperatorInner>, job: String, run_id: u64) -> Self {
        Self {
            inner,
            job,
            run_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let now_ms = self.inner.clock.now_ms();
        let err_msg = format!("job '{}' thread exited unexpectedly", self.job);
        let transitioned = {
            let mut st = self.inner.state.lock().unwrap();
            if let Some(rt) = st.jobs.get_mut(&self.job) {
                if rt.run_id == self.run_id {
                    rt.active = false;
                    rt.stop_flag = None;
                    if rt.oneshot_stop.is_none() {
                        rt.busy = false;
                    }
                    rt.status.state = JobState::Error;
                    rt.status.next_run = None;
                    rt.status.last_error = Some(JobError {
                        code: "job_panicked".to_string(),
                        message: err_msg.clone(),
                    });
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if transitioned {
            persist_status(&self.inner);
            self.inner
                .events
                .job_state(&self.job, JobState::Error.as_str());
            self.inner.events.alarm(&self.job, "error", &err_msg);
            self.inner.logger.log(
                now_ms,
                &self.job,
                "error",
                "job_state",
                json!({"state": "error", "error": err_msg}),
            );
        }
    }
}

impl Operator {
    pub fn new(
        deps: Arc<dyn Deps>,
        clock: Arc<dyn Clock>,
        events: Arc<dyn EventSink>,
        persistence_dir: Option<PathBuf>,
    ) -> Self {
        let logger = Logger::new(persistence_dir.clone());
        Self::with_logger(deps, clock, events, persistence_dir, logger)
    }

    pub fn with_logger(
        deps: Arc<dyn Deps>,
        clock: Arc<dyn Clock>,
        events: Arc<dyn EventSink>,
        persistence_dir: Option<PathBuf>,
        logger: Logger,
    ) -> Self {
        let config = OperatorConfig::default();
        let mut jobs = BTreeMap::new();
        for name in KNOWN_JOBS {
            let interval_s = config.interval_s(name).unwrap_or(5);
            jobs.insert(
                name.to_string(),
                JobRuntime {
                    status: JobStatus::new(interval_s),
                    active: false,
                    run_id: 0,
                    stop_flag: None,
                    busy: false,
                    oneshot_stop: None,
                },
            );
        }

        let op = Self {
            inner: Arc::new(OperatorInner {
                deps,
                clock,
                events,
                logger,
                eth_init: EthInit::new(),
                gate_pause_ms: AtomicU64::new(crate::outbound::gate::CALL_PAUSE.as_millis() as u64),
                node_gap_ms: AtomicU64::new(crate::outbound::node::GET_GAP.as_millis() as u64),
                io_lock: Mutex::new(()),
                relay: Mutex::new(None),
                state: Mutex::new(OperatorState {
                    config,
                    persistence_dir: None,
                    next_run_id: 0,
                    jobs,
                }),
            }),
        };

        if let Some(dir) = persistence_dir {
            op.set_persistence_dir(dir);
        }
        op
    }

    /// Attach persistence directory (from `on_context_ready`): loads `config.json` if present,
    /// directs `operator.log` there, and writes `status.json`.
    pub fn set_persistence_dir(&self, dir: PathBuf) {
        self.inner.logger.set_persistence_dir(dir.clone());
        let now_ms = self.inner.clock.now_ms();

        let load_res = {
            let _io = self.inner.io_lock.lock().unwrap();
            let res = OperatorConfig::load_from_dir(&dir);
            let mut st = self.inner.state.lock().unwrap();
            st.persistence_dir = Some(dir.clone());
            if let Ok(Some(cfg)) = &res {
                apply_config_locked(&mut st, cfg.clone());
            }
            if let Some(rt) = st.jobs.get_mut(JOB_OUTBOUND_WATCH) {
                rt.status.watch = watch::last_status(&dir.join(WATCH_DIR));
            }
            if let Some(rt) = st.jobs.get_mut(JOB_OUTBOUND_PREP) {
                rt.status.prep = watch::last_status(&dir.join(PREP_DIR));
            }
            if let Some(rt) = st.jobs.get_mut(JOB_CLAIM_RELAY) {
                // the last snapshot of an earlier run: nothing listens before a start
                rt.status.relay = watch::last_status(&dir.join(RELAY_DIR)).map(|mut v| {
                    v["listening"] = Value::Null;
                    v
                });
            }
            res
        };

        let mut autostart = Vec::new();
        match load_res {
            Ok(Some(cfg)) => {
                self.inner.logger.log(
                    now_ms,
                    "operator",
                    "info",
                    "config_loaded",
                    cfg.redacted_view(),
                );
                autostart = cfg.autostart_jobs();
            }
            Ok(None) => {}
            Err(err) => {
                self.inner.events.alarm("operator", "error", &err);
                self.inner.logger.log(
                    now_ms,
                    "operator",
                    "error",
                    "config_load_failed",
                    json!({"error": err}),
                );
            }
        }

        persist_status(&self.inner);
        // the jobs marked autostart, with no lock held (start takes them itself)
        for job in autostart {
            self.autostart(&job);
        }
    }

    /// Starts `job` because the stored config marks it `autostart`; logs what happened, and raises an alarm when it
    /// could not start.
    fn autostart(&self, job: &str) {
        let answer = self.start(job);
        let v: Value = serde_json::from_str(&answer).unwrap_or(Value::Null);
        let now_ms = self.inner.clock.now_ms();
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            self.inner
                .logger
                .log(now_ms, job, "info", "autostart", json!({"started": true}));
        } else {
            let msg = v["error"]["message"].as_str().unwrap_or("could not start").to_string();
            self.inner.events.alarm(job, "error", &format!("autostart: {msg}"));
            self.inner.logger.log(
                now_ms,
                job,
                "error",
                "autostart",
                json!({"started": false, "error": v.get("error").cloned().unwrap_or(Value::Null)}),
            );
        }
    }

    pub fn configure(&self, json_str: &str) -> String {
        let now_ms = self.inner.clock.now_ms();
        let cfg = match OperatorConfig::parse_and_validate(json_str) {
            Ok(c) => c,
            Err(msg) => {
                self.inner.logger.log(
                    now_ms,
                    "operator",
                    "warn",
                    "configure_rejected",
                    json!({"error": msg}),
                );
                return err_json("invalid_config", &msg);
            }
        };
        if let Err(msg) = cfg.check_files() {
            self.inner.logger.log(
                now_ms,
                "operator",
                "warn",
                "configure_rejected",
                json!({"error": msg}),
            );
            return err_json("invalid_config", &msg);
        }

        let persist_err = {
            let _io = self.inner.io_lock.lock().unwrap();
            let dir_opt = self.inner.state.lock().unwrap().persistence_dir.clone();
            if let Some(dir) = dir_opt {
                cfg.save_to_dir(&dir).err()
            } else {
                None
            }
        };

        if let Some(err) = persist_err {
            self.inner.logger.log(
                now_ms,
                "operator",
                "error",
                "config_save_failed",
                json!({"error": err}),
            );
            return err_json("persist_error", &err);
        }

        {
            let mut st = self.inner.state.lock().unwrap();
            apply_config_locked(&mut st, cfg.clone());
        }

        persist_status(&self.inner);
        let redacted = cfg.redacted_view();
        self.inner
            .logger
            .log(now_ms, "operator", "info", "configured", redacted.clone());

        json!({
            "ok": true,
            "config": redacted,
        })
        .to_string()
    }

    pub fn start(&self, job: &str) -> String {
        if !is_known_job(job) {
            return err_json("unknown_job", &format!("unknown job '{job}'"));
        }
        if let Some(refusal) = watch_refusal(&self.inner, job) {
            return refusal;
        }

        let now_ms = self.inner.clock.now_ms();
        let (run_id, stop_flag) = {
            let mut st = self.inner.state.lock().unwrap();
            let rt = st.jobs.get(job).expect("known job initialized");
            if rt.active {
                let code = if rt.status.state == JobState::Stopping {
                    "job_stopping"
                } else {
                    "already_running"
                };
                return err_json(
                    code,
                    &format!("job '{job}' is already {}", rt.status.state.as_str()),
                );
            }
            st.next_run_id = st.next_run_id.wrapping_add(1);
            let run_id = st.next_run_id;
            let stop_flag = Arc::new(AtomicBool::new(false));
            let rt = st.jobs.get_mut(job).expect("known job initialized");
            rt.active = true;
            rt.run_id = run_id;
            rt.stop_flag = Some(Arc::clone(&stop_flag));
            rt.status.state = JobState::Running;
            rt.status.next_run = Some(format_rfc3339_ms(now_ms));
            (run_id, stop_flag)
        };

        persist_status(&self.inner);
        self.inner
            .events
            .job_state(job, JobState::Running.as_str());
        self.inner
            .logger
            .log(now_ms, job, "info", "job_state", json!({"state": "running"}));

        let inner = Arc::clone(&self.inner);
        let job_name = job.to_string();
        std::thread::spawn(move || {
            run_job_loop(inner, job_name, run_id, stop_flag);
        });

        json!({
            "ok": true,
            "job": job,
            "state": JobState::Running.as_str(),
        })
        .to_string()
    }

    pub fn stop(&self, job: &str) -> String {
        if !is_known_job(job) {
            return err_json("unknown_job", &format!("unknown job '{job}'"));
        }

        let now_ms = self.inner.clock.now_ms();
        let (new_state, transitioned, flag_to_set) = {
            let mut st = self.inner.state.lock().unwrap();
            let rt = st.jobs.get_mut(job).expect("known job initialized");
            if let Some(f) = &rt.oneshot_stop {
                f.store(true, Ordering::SeqCst);
            }
            if rt.active {
                let flag = rt.stop_flag.clone();
                let changed = rt.status.state != JobState::Stopping;
                rt.status.state = JobState::Stopping;
                rt.status.next_run = None;
                (JobState::Stopping, changed, flag)
            } else {
                let changed = rt.status.state != JobState::Stopped;
                rt.status.state = JobState::Stopped;
                rt.status.next_run = None;
                (JobState::Stopped, changed, None)
            }
        };

        if transitioned {
            persist_status(&self.inner);
            self.inner.events.job_state(job, new_state.as_str());
            self.inner.logger.log(
                now_ms,
                job,
                "info",
                "job_state",
                json!({"state": new_state.as_str()}),
            );
        }

        // Signal the job thread AFTER emitting "stopping" so event order is strictly
        // running -> stopping -> stopped.
        if let Some(flag) = flag_to_set {
            flag.store(true, Ordering::SeqCst);
        }

        json!({
            "ok": true,
            "job": job,
            "state": new_state.as_str(),
        })
        .to_string()
    }

    pub fn status_snapshot(&self) -> OperatorStatus {
        build_status_snapshot(&self.inner)
    }

    pub fn status(&self) -> String {
        let snap = self.status_snapshot();
        serde_json::to_string(&snap).unwrap_or_else(|e| err_json("serialize_error", &e.to_string()))
    }

    /// Execute one tick directly on the caller's thread without starting the job loop (noop, probe), or start one
    /// tick on a detached thread and return at once (outbound_watch: a tick reads the node for minutes;
    /// outbound_prep: a tick may run the executor's steps for hours; the result comes as `step_done` (and `alarm`)
    /// and in `status()`).
    pub fn run_once(&self, job: &str) -> String {
        if !is_known_job(job) {
            return err_json("unknown_job", &format!("unknown job '{job}'"));
        }
        if job == JOB_OUTBOUND_WATCH || job == JOB_OUTBOUND_PREP || job == JOB_CLAIM_RELAY {
            return self.run_once_detached(job);
        }

        let outcome = execute_tick(&self.inner, job, None, &Arc::new(AtomicBool::new(false)));
        if let Some(err) = outcome.error {
            json!({
                "ok": false,
                "job": job,
                "tick": outcome.tick,
                "detail": outcome.detail,
                "error": err,
            })
            .to_string()
        } else {
            json!({
                "ok": true,
                "job": job,
                "tick": outcome.tick,
                "detail": outcome.detail,
            })
            .to_string()
        }
    }

    fn run_once_detached(&self, job: &str) -> String {
        if let Some(refusal) = watch_refusal(&self.inner, job) {
            return refusal;
        }
        let stop = Arc::new(AtomicBool::new(false));
        {
            let mut st = self.inner.state.lock().unwrap();
            let rt = st.jobs.get_mut(job).expect("known job initialized");
            if rt.busy {
                return err_json(
                    "busy",
                    &format!("a tick of '{job}' is running: its result comes as step_done and in status()"),
                );
            }
            rt.busy = true;
            rt.oneshot_stop = Some(Arc::clone(&stop));
        }
        let now_ms = self.inner.clock.now_ms();
        self.inner.logger.log(now_ms, job, "info", "run_once_started", json!({}));
        let inner = Arc::clone(&self.inner);
        let job_name = job.to_string();
        std::thread::spawn(move || {
            let _guard = OneShotGuard {
                inner: Arc::clone(&inner),
                job: job_name.clone(),
            };
            execute_tick(&inner, &job_name, None, &stop);
        });
        json!({
            "ok": true,
            "job": job,
            "started": true,
            "note": "the tick runs on its own thread: its result comes as step_done (and alarm) and in status()",
        })
        .to_string()
    }

    /// Test and owner knob: outbound_watch's pause between gate calls and gap between node GETs.
    pub fn set_watch_pacing(&self, gate_pause: Duration, node_gap: Duration) {
        self.inner.gate_pause_ms.store(gate_pause.as_millis() as u64, Ordering::SeqCst);
        self.inner.node_gap_ms.store(node_gap.as_millis() as u64, Ordering::SeqCst);
    }

    /// Describe what the next tick of `job` would call, calling nothing.
    pub fn plan(&self, job: &str) -> String {
        if !is_known_job(job) {
            return err_json("unknown_job", &format!("unknown job '{job}'"));
        }
        if job == JOB_OUTBOUND_WATCH {
            return plan_watch(&self.inner);
        }
        if job == JOB_OUTBOUND_PREP {
            return plan_prep(&self.inner);
        }
        if job == JOB_CLAIM_RELAY {
            return plan_relay(&self.inner);
        }

        let (chain_id, interval_s, next_tick) = {
            let st = self.inner.state.lock().unwrap();
            let rt = st.jobs.get(job).expect("known job initialized");
            (
                st.config.chain_id,
                rt.status.interval_s,
                rt.status.ticks.saturating_add(1),
            )
        };

        match job {
            JOB_NOOP => json!({
                "ok": true,
                "job": JOB_NOOP,
                "interval_s": interval_s,
                "next_tick": next_tick,
                "calls": [],
            })
            .to_string(),
            JOB_PROBE => json!({
                "ok": true,
                "job": JOB_PROBE,
                "chain_id": chain_id,
                "interval_s": interval_s,
                "next_tick": next_tick,
                "calls": [
                    {
                        "module": "eth_rpc_module",
                        "method": "block_number",
                        "args": { "chain_id": chain_id },
                        "timeout_s": DEP_TIMEOUT_S,
                    },
                    {
                        "module": "lez_core",
                        "interface": "lez_core_iface",
                        "method": "get_current_block_height",
                        "args": {},
                        "timeout_s": DEP_TIMEOUT_S,
                    }
                ],
            })
            .to_string(),
            _ => unreachable!("validated by is_known_job"),
        }
    }

    /// Signal every running job to stop and wait at most `UNLOAD_TIMEOUT_MS` (2 s) total
    /// by sleep-polling shared state (never joining job threads).
    /// Returns `true` if every job reported `stopped` before the deadline.
    pub fn shutdown(&self) -> bool {
        let now_ms = self.inner.clock.now_ms();
        let mut stopping_jobs = Vec::new();
        let mut flags_to_set = Vec::new();
        {
            let mut st = self.inner.state.lock().unwrap();
            for (name, rt) in st.jobs.iter_mut() {
                if let Some(flag) = &rt.oneshot_stop {
                    flags_to_set.push(Arc::clone(flag));
                }
                if rt.active {
                    if let Some(flag) = &rt.stop_flag {
                        flags_to_set.push(Arc::clone(flag));
                    }
                    if rt.status.state != JobState::Stopping {
                        rt.status.state = JobState::Stopping;
                        rt.status.next_run = None;
                        stopping_jobs.push(name.clone());
                    }
                }
            }
        }

        if !stopping_jobs.is_empty() {
            persist_status(&self.inner);
            for job in &stopping_jobs {
                self.inner
                    .events
                    .job_state(job, JobState::Stopping.as_str());
            }
        }
        for flag in flags_to_set {
            flag.store(true, Ordering::SeqCst);
        }
        self.inner.logger.log(
            now_ms,
            "operator",
            "info",
            "unload_started",
            json!({"stopping_jobs": stopping_jobs}),
        );

        let deadline_ms = self.inner.clock.now_ms().saturating_add(UNLOAD_TIMEOUT_MS);
        let poll_step = Duration::from_millis(UNLOAD_POLL_SLICE_MS);
        loop {
            let remaining_active = active_job_names(&self.inner);
            if remaining_active.is_empty() {
                let done_ms = self.inner.clock.now_ms();
                self.inner.logger.log(
                    done_ms,
                    "operator",
                    "info",
                    "unload_complete",
                    json!({"timed_out": false}),
                );
                return true;
            }
            let now = self.inner.clock.now_ms();
            if now >= deadline_ms {
                self.inner.logger.log(
                    now,
                    "operator",
                    "warn",
                    "unload_timeout",
                    json!({"timed_out": true, "still_active": remaining_active}),
                );
                return false;
            }
            let rem = Duration::from_millis(deadline_ms - now);
            self.inner.clock.sleep(rem.min(poll_step));
        }
    }
}

fn run_job_loop(
    inner: Arc<OperatorInner>,
    job: String,
    run_id: u64,
    stop_flag: Arc<AtomicBool>,
) {
    let mut guard = PanicGuard::new(Arc::clone(&inner), job.clone(), run_id);

    while !stop_flag.load(Ordering::SeqCst) {
        let interval_s = {
            let st = inner.state.lock().unwrap();
            st.config.interval_s(&job).unwrap_or(5)
        };
        let next_run_ms = inner
            .clock
            .now_ms()
            .saturating_add(interval_s.saturating_mul(1_000));

        // Execute the tick; if stop was requested during the tick, do not schedule a future run.
        let scheduled_next = if stop_flag.load(Ordering::SeqCst) {
            None
        } else {
            Some(next_run_ms)
        };
        // one tick at a time: wait (sleeping, on shared state only) while a detached run_once tick runs
        let mut claimed = false;
        while !stop_flag.load(Ordering::SeqCst) {
            {
                let mut st = inner.state.lock().unwrap();
                let rt = st.jobs.get_mut(&job).expect("known job initialized");
                if !rt.busy {
                    rt.busy = true;
                    claimed = true;
                }
            }
            if claimed {
                break;
            }
            inner.clock.sleep(Duration::from_millis(SLEEP_SLICE_MS));
        }
        if !claimed {
            break;
        }
        let _ = execute_tick(&inner, &job, scheduled_next, &stop_flag);
        {
            let mut st = inner.state.lock().unwrap();
            if let Some(rt) = st.jobs.get_mut(&job) {
                rt.busy = false;
            }
        }

        let sleep_until = inner
            .clock
            .now_ms()
            .saturating_add(interval_s.saturating_mul(1_000));
        // Update next_run to reflect completion time + interval if still running.
        if !stop_flag.load(Ordering::SeqCst) {
            let mut st = inner.state.lock().unwrap();
            if let Some(rt) = st.jobs.get_mut(&job) {
                if rt.run_id == run_id && rt.status.state == JobState::Running {
                    rt.status.next_run = Some(format_rfc3339_ms(sleep_until));
                }
            }
            drop(st);
            persist_status(&inner);
        }

        let slice = Duration::from_millis(SLEEP_SLICE_MS);
        while !stop_flag.load(Ordering::SeqCst) {
            let now = inner.clock.now_ms();
            if now >= sleep_until {
                break;
            }
            let rem = Duration::from_millis(sleep_until - now);
            inner.clock.sleep(rem.min(slice));
        }
    }

    guard.disarm();

    let now_ms = inner.clock.now_ms();
    let is_current_run = {
        let st = inner.state.lock().unwrap();
        st.jobs
            .get(&job)
            .map(|rt| rt.run_id == run_id)
            .unwrap_or(false)
    };
    if is_current_run {
        inner.events.job_state(&job, JobState::Stopped.as_str());
        inner
            .logger
            .log(now_ms, &job, "info", "job_state", json!({"state": "stopped"}));
        let transitioned = {
            let mut st = inner.state.lock().unwrap();
            if let Some(rt) = st.jobs.get_mut(&job) {
                if rt.run_id == run_id {
                    rt.active = false;
                    rt.stop_flag = None;
                    rt.status.state = JobState::Stopped;
                    rt.status.next_run = None;
                    if let Some(v) = rt.status.relay.as_mut().filter(|_| job == JOB_CLAIM_RELAY) {
                        v["listening"] = Value::Null;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if transitioned {
            persist_status(&inner);
        }
    }
}

fn execute_tick(
    inner: &Arc<OperatorInner>,
    job: &str,
    next_run_ms: Option<u64>,
    stop: &Arc<AtomicBool>,
) -> TickOutcome {
    let chain_id = inner.state.lock().unwrap().config.chain_id;

    // Never hold `state` lock across dependency calls.
    let watch_run = (job == JOB_OUTBOUND_WATCH).then(|| run_watch_tick(inner, stop));
    let prep_run = (job == JOB_OUTBOUND_PREP).then(|| run_prep_tick(inner, stop));
    let relay_run = (job == JOB_CLAIM_RELAY).then(|| run_relay_tick(inner, stop));
    if matches!(&watch_run, Some(WatchRun::Stopped))
        || matches!(&prep_run, Some(PrepRun::Stopped))
        || matches!(&relay_run, Some(RelayRun::Stopped))
    {
        // asked to stop part way: nothing is recorded (the job's files stay as the last finished tick left them)
        let now_ms = inner.clock.now_ms();
        inner.logger.log(now_ms, job, "info", "tick_stopped", json!({}));
        let tick = inner.state.lock().unwrap().jobs[job].status.ticks;
        let detail = json!({"tick": tick, "stopped": true});
        return TickOutcome {
            tick,
            detail_json: detail.to_string(),
            detail,
            error: None,
        };
    }
    let (eth_res, lez_res) = match job {
        JOB_NOOP | JOB_OUTBOUND_WATCH | JOB_OUTBOUND_PREP | JOB_CLAIM_RELAY => (None, None),
        JOB_PROBE => {
            let eth = normalize_eth_result(eth_call(inner, job, || inner.deps.eth_block(chain_id)));
            let lez = inner.deps.lez_height();
            (Some(eth), Some(lez))
        }
        _ => unreachable!("validated by is_known_job"),
    };

    let now_ms = inner.clock.now_ms();
    let now_rfc = format_rfc3339_ms(now_ms);

    let repeated_error;
    let outcome = {
        let mut st = inner.state.lock().unwrap();
        let rt = st.jobs.get_mut(job).expect("known job initialized");
        rt.status.ticks = rt.status.ticks.saturating_add(1);
        let tick = rt.status.ticks;

        let (detail, error) = match job {
            JOB_NOOP => (json!({"tick": tick}), None),
            JOB_PROBE => {
                let eth = eth_res.expect("probe calls eth");
                let lez = lez_res.expect("probe calls lez");
                let eth_val = match &eth {
                    Ok(v) => json!({"ok": true, "result": v}),
                    Err(e) => json!({"ok": false, "error": e}),
                };
                let lez_val = match &lez {
                    Ok(h) => json!({"ok": true, "height": h}),
                    Err(e) => json!({"ok": false, "error": e}),
                };
                let err = match (&eth, &lez) {
                    (Ok(_), Ok(_)) => None,
                    (Err(e), Ok(_)) => Some(JobError {
                        code: "eth_rpc_error".to_string(),
                        message: e.clone(),
                    }),
                    (Ok(_), Err(e)) => Some(JobError {
                        code: "lez_core_error".to_string(),
                        message: e.clone(),
                    }),
                    (Err(e1), Err(e2)) => Some(JobError {
                        code: "probe_error".to_string(),
                        message: format!("eth: {e1}; lez: {e2}"),
                    }),
                };
                (
                    json!({
                        "tick": tick,
                        "chain_id": chain_id,
                        "eth": eth_val,
                        "lez": lez_val,
                    }),
                    err,
                )
            }
            JOB_OUTBOUND_WATCH => match watch_run.as_ref().expect("the watch ran") {
                WatchRun::NotConfigured => (
                    json!({"tick": tick, "configured": false}),
                    Some(JobError {
                        code: "not_configured".to_string(),
                        message: NOT_CONFIGURED.to_string(),
                    }),
                ),
                WatchRun::NoFolder => (
                    json!({"tick": tick}),
                    Some(JobError {
                        code: "no_persistence".to_string(),
                        message: NO_FOLDER.to_string(),
                    }),
                ),
                WatchRun::Stopped => unreachable!("returned above"),
                WatchRun::Done(r) => {
                    rt.status.watch = Some(r.status.clone());
                    (
                        json!({"tick": tick, "level": r.level.as_str(), "line": r.line, "watch": r.status}),
                        watch_error(r),
                    )
                }
            },
            JOB_OUTBOUND_PREP => match prep_run.as_ref().expect("the prep ran") {
                PrepRun::NotConfigured => (
                    json!({"tick": tick, "configured": false}),
                    Some(JobError {
                        code: "not_configured".to_string(),
                        message: PREP_NOT_CONFIGURED.to_string(),
                    }),
                ),
                PrepRun::NoFolder => (
                    json!({"tick": tick}),
                    Some(JobError {
                        code: "no_persistence".to_string(),
                        message: PREP_NO_FOLDER.to_string(),
                    }),
                ),
                PrepRun::Stopped => unreachable!("returned above"),
                PrepRun::Done(r) => {
                    rt.status.prep = Some(r.status.clone());
                    (
                        json!({"tick": tick, "level": r.level.as_str(), "line": r.line, "prep": r.status}),
                        prep_error(r),
                    )
                }
            },
            JOB_CLAIM_RELAY => match relay_run.as_ref().expect("the relay ran") {
                RelayRun::NotConfigured => (
                    json!({"tick": tick, "configured": false}),
                    Some(JobError {
                        code: "not_configured".to_string(),
                        message: RELAY_NOT_CONFIGURED.to_string(),
                    }),
                ),
                RelayRun::NoFolder => (
                    json!({"tick": tick}),
                    Some(JobError {
                        code: "no_persistence".to_string(),
                        message: RELAY_NO_FOLDER.to_string(),
                    }),
                ),
                RelayRun::Stopped => unreachable!("returned above"),
                RelayRun::Failed(e, checks) => {
                    rt.status.relay = Some(json!({"listening": null, "started": false, "error": e, "checks": checks}));
                    (
                        json!({"tick": tick, "started": false, "checks": checks}),
                        Some(JobError {
                            code: "relay_start_failed".to_string(),
                            message: e.clone(),
                        }),
                    )
                }
                RelayRun::Done(v, err) => {
                    rt.status.relay = Some(v.clone());
                    (
                        json!({"tick": tick, "relay": v}),
                        err.as_ref().map(|e| JobError {
                            code: "relay_read_error".to_string(),
                            message: e.clone(),
                        }),
                    )
                }
            },
            _ => unreachable!("validated by is_known_job"),
        };

        rt.status.last_step = Some(LastStep {
            time: now_rfc,
            detail: detail.clone(),
        });
        // claim_relay ticks every few seconds: the same error again is not alarmed again
        repeated_error = job == JOB_CLAIM_RELAY && error.is_some() && rt.status.last_error == error;
        rt.status.last_error = error.clone();
        if let Some(next_ms) = next_run_ms {
            if rt.status.state == JobState::Running {
                rt.status.next_run = Some(format_rfc3339_ms(next_ms));
            }
        }

        let detail_json = detail.to_string();
        TickOutcome {
            tick,
            detail,
            detail_json,
            error,
        }
    };

    persist_status(inner);
    inner.events.step_done(job, &outcome.detail_json);

    let level = if outcome.error.is_some() {
        "error"
    } else {
        "info"
    };
    inner
        .logger
        .log(now_ms, job, level, "step_done", outcome.detail.clone());

    let own_alarm = match (&watch_run, &prep_run) {
        (Some(WatchRun::Done(r)), _) => Some((r.alert, r.level, r.line.as_str())),
        (_, Some(PrepRun::Done(r))) => Some((r.alert, r.level, r.line.as_str())),
        _ => None,
    };
    if let Some((alert, level, line)) = own_alarm {
        // the job's own alarm: on a page, and on a level that changed (its level stands for any error too)
        if alert {
            inner.events.alarm(job, level.as_str(), line);
            inner.logger.log(
                now_ms,
                job,
                if level == watch::Level::Ok { "info" } else { "warn" },
                "alarm",
                json!({"level": level.as_str(), "message": line}),
            );
        }
    } else if let Some(err) = outcome.error.as_ref().filter(|_| !repeated_error) {
        inner.events.alarm(job, "error", &err.message);
        inner.logger.log(
            now_ms,
            job,
            "error",
            "alarm",
            json!({"code": err.code, "message": err.message}),
        );
    }

    outcome
}

const NOT_CONFIGURED: &str =
    "outbound_watch has no gate and node_url: configure jobs.outbound_watch {\"gate\": ..., \"node_url\": ...} first";
const NO_FOLDER: &str = "outbound_watch keeps its state in the module's persistence folder, and there is none yet";

/// How a watch tick went.
enum WatchRun {
    NotConfigured,
    NoFolder,
    Stopped,
    Done(TickResult),
}

/// The gate through `eth_rpc_module.raw_rpc` on the configured chain, `init_defaults` first when needed.
struct JobGate<'a> {
    inner: &'a OperatorInner,
    chain_id: i64,
    job: &'static str,
}

impl GateRpc for JobGate<'_> {
    fn raw_rpc(&self, method: &str, params_json: &str, timeout: Duration) -> Result<String, String> {
        eth_call(self.inner, self.job, || {
            self.inner.deps.eth_raw_rpc(self.chain_id, method, params_json, timeout)
        })
    }
}

/// The node's HTTP API at the configured URL.
struct JobNode<'a> {
    deps: &'a dyn Deps,
    url: String,
}

impl NodeGet for JobNode<'_> {
    fn get(&self, path: &str, stop: &AtomicBool) -> Result<Value, String> {
        self.deps.node_get(&self.url, path, stop)
    }
}

/// Clears a detached `run_once` tick's marks when its thread ends, even by a panic.
struct OneShotGuard {
    inner: Arc<OperatorInner>,
    job: String,
}

impl Drop for OneShotGuard {
    fn drop(&mut self) {
        let panicked = std::thread::panicking();
        {
            let mut st = self.inner.state.lock().unwrap();
            if let Some(rt) = st.jobs.get_mut(&self.job) {
                rt.busy = false;
                rt.oneshot_stop = None;
                if panicked {
                    rt.status.last_error = Some(JobError {
                        code: "job_panicked".to_string(),
                        message: format!("a run_once tick of '{}' panicked", self.job),
                    });
                }
            }
        }
        if panicked {
            persist_status(&self.inner);
            self.inner
                .events
                .alarm(&self.job, "error", &format!("a run_once tick of '{}' panicked", self.job));
        }
    }
}

/// Why outbound_watch or outbound_prep cannot start or run once now, if it cannot.
fn watch_refusal(inner: &OperatorInner, job: &str) -> Option<String> {
    let st = inner.state.lock().unwrap();
    let (configured, not_configured, no_folder) = match job {
        JOB_OUTBOUND_WATCH => {
            (st.config.jobs.get(job).and_then(JobConfig::watch).is_some(), NOT_CONFIGURED, NO_FOLDER)
        }
        JOB_OUTBOUND_PREP => {
            (st.config.jobs.get(job).and_then(|j| j.prep(None)).is_some(), PREP_NOT_CONFIGURED, PREP_NO_FOLDER)
        }
        JOB_CLAIM_RELAY => {
            (st.config.jobs.get(job).and_then(JobConfig::relay).is_some(), RELAY_NOT_CONFIGURED, RELAY_NO_FOLDER)
        }
        _ => return None,
    };
    if !configured {
        return Some(err_json("not_configured", not_configured));
    }
    if st.persistence_dir.is_none() {
        return Some(err_json("no_persistence", no_folder));
    }
    None
}

const PREP_NOT_CONFIGURED: &str = "outbound_prep has no gate, node_url, lez_rpc, outbound_host and l1sig: configure \
     jobs.outbound_prep {\"gate\": ..., \"node_url\": ..., \"lez_rpc\": ..., \"outbound_host\": ..., \"l1sig\": ...} first";
const PREP_NO_FOLDER: &str = "outbound_prep keeps its state in the module's persistence folder, and there is none yet";

const RELAY_NOT_CONFIGURED: &str = "claim_relay has no relay settings: configure jobs.claim_relay {\"relay\": {\"listen\": ..., \
     \"sequencer\": ..., \"cli\": ..., \"wallet_config\": ..., \"wallet_storage\": ..., \"bridge\": ..., \"token_program\": ..., \
     \"payer\": ...}} and the top-level password_file first";
const RELAY_NO_FOLDER: &str = "claim_relay keeps its state in the module's persistence folder, and there is none yet";

/// How a relay tick went.
enum RelayRun {
    NotConfigured,
    NoFolder,
    Stopped,
    /// The relay did not open (the wallet, the sequencer, the binding, the listener): why, and each check made.
    Failed(String, Vec<Value>),
    /// A reconcile pass: the relay's snapshot, and the read that failed, if one did.
    Done(Value, Option<String>),
}

/// The relay's log lines that also go to the operator's log; those that raise an alarm, at what level.
fn relay_event_level(event: &str) -> Option<(&'static str, bool)> {
    match event {
        "STOP" | "error" => Some(("error", true)),
        "UNCERTAIN" | "STALE" => Some(("warn", true)),
        "start" | "SENT" | "SUBMITTED" | "INCLUDED" | "LANDED" | "DROPPED" | "repost" | "retry" => Some(("info", false)),
        _ => None,
    }
}

fn relay_alarm_text(event: &str, line: &Value) -> String {
    let f = |k: &str| line.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    match event {
        "STOP" => format!("the relay refuses relays: {}", f("reason")),
        "UNCERTAIN" => format!("a relayed transaction may have posted and is not confirmed (nullifier {}): it settles from the chain", f("nullifier")),
        "STALE" => format!("a relayed transaction is still not in a block (nullifier {}): it may be posted again", f("nullifier")),
        _ => format!("relay error: {}{}", f("error"), if f("note").is_empty() { String::new() } else { format!(" ({})", f("note")) }),
    }
}

/// The relay's log lines to the operator's log and alarms (a weak link: the relay never keeps the operator alive).
fn relay_events(inner: &Arc<OperatorInner>) -> crate::relay::service::OnEvent {
    let weak = Arc::downgrade(inner);
    Box::new(move |event, line| {
        let (Some(inner), Some((level, alarm))) = (weak.upgrade(), relay_event_level(event)) else { return };
        inner.logger.log(inner.clock.now_ms(), JOB_CLAIM_RELAY, level, &format!("relay_{event}"), line.clone());
        if alarm {
            inner.events.alarm(JOB_CLAIM_RELAY, level, &relay_alarm_text(event, line));
        }
    })
}

/// One relay tick: the loop's first tick opens the relay (the wallet, the checks, the listener), every tick makes a
/// reconcile pass. A `run_once` uses the loop's relay while it runs, else opens one without a listener for the pass.
/// No lock is held across a call.
fn run_relay_tick(inner: &Arc<OperatorInner>, stop: &Arc<AtomicBool>) -> RelayRun {
    use crate::relay::service::Service;
    let (job, password_file, dir, from_loop) = {
        let st = inner.state.lock().unwrap();
        let rt = &st.jobs[JOB_CLAIM_RELAY];
        (
            st.config.jobs.get(JOB_CLAIM_RELAY).and_then(JobConfig::relay),
            st.config.password_file.clone(),
            st.persistence_dir.clone(),
            rt.stop_flag.as_ref().is_some_and(|f| Arc::ptr_eq(f, stop)),
        )
    };
    let Some(job) = job else { return RelayRun::NotConfigured };
    let Some(dir) = dir else { return RelayRun::NoFolder };
    if stop.load(Ordering::SeqCst) {
        return RelayRun::Stopped;
    }
    let current = inner.relay.lock().unwrap().clone();
    let running = current.clone().filter(|s| !s.stop_flag().load(Ordering::SeqCst) && (!from_loop || Arc::ptr_eq(s.stop_flag(), stop)));
    let svc = match running {
        Some(s) => s,
        None => {
            // a stopped relay's last request finishes (and writes) before a new one reads the folder
            if let Some(old) = current.filter(|s| s.stop_flag().load(Ordering::SeqCst)) {
                old.quiesce();
            }
            let lez: Arc<dyn crate::relay::chain::LezCore> = Arc::new(DepsLez(Arc::clone(&inner.deps)));
            let opened = Service::open(
                job.clone(),
                dir.join(RELAY_DIR),
                password_file.map(PathBuf::from),
                lez,
                Arc::clone(stop),
                relay_events(inner),
                from_loop,
            );
            match opened {
                Ok(s) => {
                    if from_loop {
                        *inner.relay.lock().unwrap() = Some(Arc::clone(&s));
                    }
                    s
                }
                Err(_) if stop.load(Ordering::SeqCst) => return RelayRun::Stopped,
                Err((e, checks)) => return RelayRun::Failed(e, checks),
            }
        }
    };
    let r = svc.pass();
    if stop.load(Ordering::SeqCst) {
        return RelayRun::Stopped;
    }
    let mut v = match &r {
        Ok(v) => v.clone(),
        Err(_) => svc.snapshot(),
    };
    if svc.job != job {
        v["note"] = json!("the config changed while the relay runs: stop and start claim_relay to apply it");
    }
    RelayRun::Done(v, r.err())
}

/// claim_relay's plan: its settings, what it knows, and every call a request and a pass make (calling nothing).
fn plan_relay(inner: &OperatorInner) -> String {
    let (job, password_file_set, dir, interval_s, next_tick, busy, running) = {
        let st = inner.state.lock().unwrap();
        let rt = &st.jobs[JOB_CLAIM_RELAY];
        (
            st.config.jobs.get(JOB_CLAIM_RELAY).and_then(JobConfig::relay),
            st.config.password_file_set(),
            st.persistence_dir.clone().map(|d| d.join(RELAY_DIR)),
            rt.status.interval_s,
            rt.status.ticks.saturating_add(1),
            rt.busy,
            rt.active,
        )
    };
    let state: Option<crate::relay::core::State> = dir
        .as_ref()
        .and_then(|d| std::fs::read_to_string(d.join(crate::relay::service::STATE_FILE)).ok())
        .and_then(|t| serde_json::from_str(&t).ok());
    let records = state.as_ref().map(|s| {
        let mut by: BTreeMap<&str, usize> = BTreeMap::new();
        for g in s.nullifiers.values() {
            *by.entry(g.status.as_str()).or_default() += 1;
        }
        json!(by)
    });
    let p = |o: Option<&std::path::PathBuf>| o.map(|p| p.display().to_string());
    let lez = |method: &str, args: Value, timeout_s: u64, when: &str| {
        json!({"module": "lez_core", "interface": "lez_core_iface", "method": method, "args": args, "timeout_s": timeout_s, "when": when})
    };
    let rpc = |method: &str, params: Value, when: &str| {
        json!({"sequencer": job.as_ref().map(|j| j.sequencer.clone()), "json_rpc": method, "params": params,
               "timeout_s": crate::relay::chain::RPC_TIMEOUT.as_secs(), "when": when})
    };
    let set = job.as_ref().map(|j| &j.settings);
    let calls = vec![
        lez("get_current_block_height", json!({}), DEP_TIMEOUT_S, "at the start, and on every pass and request (the posting rule's heights)"),
        lez("open", json!({"config_path": job.as_ref().map(|j| j.wallet_config.display().to_string()),
                            "storage_path": job.as_ref().map(|j| j.wallet_storage.display().to_string()),
                            "password": "<password_file, read at the call>", "force_rpc": true}),
            RELAY_OPEN_TIMEOUT_S, "at the start, when no wallet is open (height 0)"),
        lez("get_sequencer_addr", json!({}), RELAY_READ_TIMEOUT_S, "at the start: it must be the relay's sequencer"),
        lez("get_account_public", json!({"account_id_hex": "<the payer's, a claimer's, a nullifier's PDA>"}), RELAY_READ_TIMEOUT_S,
            "the payer's nonce at the start and on every pass; a claimer's nonce and a nullifier's PDA when a record is settled; the payer's again after any empty answer"),
        lez("get_balance", json!({"account_id_hex": "<the payer's>", "is_public": true}), RELAY_READ_TIMEOUT_S, "at the start and on every pass (status)"),
        rpc("getChannelId", json!([]), "at the start: the payer's binding"),
        rpc("getBlock", json!([1]), "at the start: the genesis hash of the binding"),
        rpc("getTransaction", json!(["<tx hash>"]), "on every pass, for each record sent and not settled"),
        json!({"runs": [
            format!("{} relay-cosign --tx-file <600 file> --bridge {} --token-program {} --payer {} --max-gas {} --max-fee {} [--submit] [--kind burn]",
                p(job.as_ref().map(|j| &j.cli)).unwrap_or_default(), set.map(|s| s.bridge.clone()).unwrap_or_default(),
                job.as_ref().map(|j| j.token_program.clone()).unwrap_or_default(), set.map(|s| s.payer.clone()).unwrap_or_default(),
                set.map_or(0, |s| s.max_gas), set.map_or(0, |s| s.max_fee)),
            format!("{} relay-payer-key --payer {}", p(job.as_ref().map(|j| &j.cli)).unwrap_or_default(), set.map(|s| s.payer.clone()).unwrap_or_default()),
        ],
        "env": ["LEE_WALLET_HOME_DIR=<folder>/cli-home", "LEE_WALLET_PASSWORD=<password_file, read at the run>", "LEZ_BRIDGE_SEQUENCER", "LEZ_BRIDGE_NETWORK (with network)"],
        "timeout_s": job.as_ref().map(|j| j.cli_timeout.as_secs()),
        "when": "a request: a check, then --submit when it passes (never with dry_run); GET /relay/info: relay-payer-key (once per payer nonce)",
        "never": "a shell, the password in argv or a file of ours, two children at once"}),
    ];
    json!({
        "ok": true,
        "job": JOB_CLAIM_RELAY,
        "configured": job.is_some() && password_file_set,
        "running": running,
        "interval_s": interval_s,
        "next_tick": next_tick,
        "busy": busy,
        "listen": job.as_ref().map(|j| j.listen.clone()),
        "routes": ["GET /relay/info", "POST /relay", "POST /relay/burn"],
        "sequencer": job.as_ref().map(|j| j.sequencer.clone()),
        "cli": p(job.as_ref().map(|j| &j.cli)),
        "wallet_config": p(job.as_ref().map(|j| &j.wallet_config)),
        "wallet_storage": p(job.as_ref().map(|j| &j.wallet_storage)),
        "binding": job.as_ref().map(|j| j.binding_path().display().to_string()),
        "bind_payer": job.as_ref().map(|j| j.bind_payer),
        "network": p(job.as_ref().and_then(|j| j.network.as_ref())),
        "auth_file_set": job.as_ref().map(|j| j.auth_file.is_some()),
        "desk_state": p(job.as_ref().and_then(|j| j.desk_state.as_ref())),
        "payer": set.map(|s| s.payer.clone()),
        "bridge": set.map(|s| s.bridge.clone()),
        "token_program": job.as_ref().map(|j| j.token_program.clone()),
        "caps": set.map(relay_caps),
        "relay_queue": job.as_ref().map(|j| j.queue),
        "folder": dir.map(|d| d.display().to_string()),
        "records": records,
        "in_flight": state.as_ref().map(|s| s.inflight.is_some()),
        "calls": calls,
    })
    .to_string()
}

/// The relay's caps as `plan` shows them.
fn relay_caps(s: &crate::relay::core::Settings) -> Value {
    let mut m = serde_json::Map::new();
    for (k, v) in [
        ("max_gas", json!(s.max_gas)),
        ("max_fee", json!(s.max_fee.to_string())),
        ("min_payer_balance", json!(s.min_payer_balance.to_string())),
        ("daily_max", json!(s.daily_max)),
        ("ip_daily_max", json!(s.ip_daily_max)),
        ("ip_daily_checks", json!(s.ip_daily_checks)),
        ("max_relays", json!(s.max_relays)),
        ("max_drops", json!(s.max_drops)),
        ("retry_after_s", json!(s.retry_after_s)),
        ("max_reposts", json!(s.max_reposts)),
        ("burns", json!(s.burns)),
        ("burn_daily_max", json!(s.burn_daily_max)),
        ("ip_daily_burns", json!(s.ip_daily_burns)),
        ("max_tx_bytes", json!(s.max_tx_bytes)),
        ("busy_retry_s", json!(s.busy_retry_s)),
        ("drop_confirm_blocks", json!(s.drop_confirm_blocks)),
        ("repost_after_blocks", json!(s.repost_after_blocks)),
        ("dry_run", json!(s.dry_run)),
        ("desk_only", json!(s.desk_only)),
    ] {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}

/// claim_relay's `lez_core` timeouts (the light client's: reads 20 s, the open 60 s).
pub const RELAY_READ_TIMEOUT_S: u64 = 20;
pub const RELAY_OPEN_TIMEOUT_S: u64 = 60;

/// How a prep tick went.
enum PrepRun {
    NotConfigured,
    NoFolder,
    Stopped,
    Done(prep::TickOut),
}

/// One prep tick (no lock held across its calls, its GETs and POSTs, or its steps).
fn run_prep_tick(inner: &OperatorInner, stop: &AtomicBool) -> PrepRun {
    let (cfg, chain_id, dir) = {
        let st = inner.state.lock().unwrap();
        let dir = st.persistence_dir.clone();
        (
            st.config.jobs.get(JOB_OUTBOUND_PREP).and_then(|j| j.prep(dir.as_ref().map(|d| d.join(WATCH_DIR)))),
            st.config.chain_id,
            dir,
        )
    };
    let Some(mut cfg) = cfg else { return PrepRun::NotConfigured };
    let Some(dir) = dir else { return PrepRun::NoFolder };
    cfg.rpc_pause = Duration::from_millis(inner.gate_pause_ms.load(Ordering::SeqCst));
    let rpc = JobGate { inner, chain_id, job: JOB_OUTBOUND_PREP };
    let node = JobNode { deps: inner.deps.as_ref(), url: cfg.node_url.clone() };
    let gap = Duration::from_millis(inner.node_gap_ms.load(Ordering::SeqCst));
    let mut l1 = HttpL1::new(&node, stop, gap);
    let mut lez = prep::HttpLez::new(&cfg.lez_rpc, stop);
    let mut steps = prep::ProcessSteps { stop };
    let now = i64::try_from(inner.clock.now_ms() / 1_000).unwrap_or(i64::MAX);
    match prep::tick(&dir.join(PREP_DIR), &cfg, &rpc, PrepPosts::Node(&mut l1), &mut lez, &mut steps, stop, now) {
        Some(r) => PrepRun::Done(r),
        None => PrepRun::Stopped,
    }
}

/// A prep tick that pages: a step failed, the gate is unread, the config or the state is missing something.
fn prep_error(r: &prep::TickOut) -> Option<JobError> {
    if r.level != watch::Level::Page {
        return None;
    }
    let code = if r.line.contains("ERROR reading the gate") { "gate_read_error" } else { "prep_page" };
    Some(JobError {
        code: code.to_string(),
        message: r.line.clone(),
    })
}

/// outbound_prep's plan: its settings, what it knows, and what a tick reads and runs (calling nothing).
fn plan_prep(inner: &OperatorInner) -> String {
    use crate::outbound::{abi, gate, http};
    let (job_cfg, chain_id, dir, interval_s, next_tick, busy) = {
        let st = inner.state.lock().unwrap();
        let rt = &st.jobs[JOB_OUTBOUND_PREP];
        (
            st.config.jobs.get(JOB_OUTBOUND_PREP).cloned(),
            st.config.chain_id,
            st.persistence_dir.clone(),
            rt.status.interval_s,
            rt.status.ticks.saturating_add(1),
            rt.busy,
        )
    };
    let cfg = job_cfg.as_ref().and_then(|j| j.prep(dir.as_ref().map(|d| d.join(WATCH_DIR))));
    let folder = dir.as_ref().map(|d| d.join(PREP_DIR));
    let state = folder.as_deref().map(prep::load_state).unwrap_or_default();
    let ready: Vec<String> = folder
        .as_ref()
        .and_then(|f| std::fs::read_dir(f.join("ready")).ok())
        .map(|d| {
            let mut v: Vec<String> = d
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect();
            v.sort();
            v
        })
        .unwrap_or_default();
    let gate_addr = cfg.as_ref().map(|c| c.gate.clone());
    let raw = |method: &str, params: Value, when: &str| {
        json!({
            "module": "eth_rpc_module", "method": "raw_rpc",
            "args": {"chain_id": chain_id, "method": method, "params": params},
            "timeout_s": gate::CALL_TIMEOUT.as_secs(), "when": when,
        })
    };
    let call = |to: Value, sel: &str, what: &str, when: &str| {
        raw("eth_call", json!([{"to": to, "data": format!("0x{sel}")}, "<the finality block>"]), &format!("{what}; {when}"))
    };
    let finality = cfg.as_ref().map(|c| c.finality).unwrap_or_default();
    let mut calls = vec![json!({
        "module": "eth_rpc_module", "method": "init_defaults", "args": {}, "timeout_s": DEP_TIMEOUT_S,
        "when": if inner.eth_init.done() { "done in this process" } else { "once per process, before the first eth call" },
    })];
    calls.push(match finality {
        gate::Finality::Finalized => raw("eth_getBlockByNumber", json!(["finalized", false]), "every tick, and again before the tail checks: the block the reads are made at"),
        gate::Finality::BelowLatest(n) => raw("eth_blockNumber", json!([]), &format!("every tick, and again before the tail checks: {n} blocks below it is the block the reads are made at")),
    });
    for (sel, what) in [
        (abi::SEL_PENDING, "pending()"),
        (abi::SEL_HALTED, "halted()"),
        (abi::SEL_DISPUTE, "dispute()"),
        (abi::SEL_TIP, "checkpointTipId()"),
        (prep::SEL_CHECKPOINT, "checkpointMsg()"),
        (abi::SEL_CHANNEL, "CHANNEL_ID()"),
        (abi::SEL_ERA, "era()"),
        (prep::SEL_UPDATE_IMAGE, "UPDATE_IMAGE_ID()"),
        (prep::SEL_CFG, "CFG_ID()"),
        (prep::SEL_VAULT, "VAULT()"),
    ] {
        calls.push(call(json!(gate_addr), sel, what, "every tick"));
    }
    calls.push(call(json!("<the gate's VAULT()>"), prep::SEL_G2STATE, "the vault's g2State()", "every tick"));
    for (sel, what) in [
        (prep::SEL_COMMITTEE, "committeeHash()"),
        (prep::SEL_THRESHOLD, "committeeThreshold()"),
        (abi::SEL_KEYS, "committeeKeys()"),
        (prep::SEL_PREV_ERA, "prevEra()"),
        (prep::SEL_TIP_HASH, "checkpointTipHash()"),
    ] {
        calls.push(call(json!(gate_addr), sel, what, "after the executor's steps: the journal tail's submit checks"));
    }
    calls.push(json!({
        "node": cfg.as_ref().map(|c| c.node_url.clone()),
        "gets": [
            "/cryptarchia/info",
            format!("/cryptarchia/blocks?slot_from=A&slot_to=B: windows of {} slots from the checkpoint post's slot up to the LIB", crate::outbound::pick::WINDOW),
            "/channel/<the gate's CHANNEL_ID>",
        ],
        "pacing_s": inner.node_gap_ms.load(Ordering::SeqCst) as f64 / 1000.0,
        "get_timeout_s": http::GET_TIMEOUT.as_secs(),
        "when": "when an update is to be prepared (none pending, none ready) and the checkpoint post's slot is known",
    }));
    calls.push(json!({
        "lez_rpc": cfg.as_ref().map(|c| c.lez_rpc.clone()),
        "posts": "JSON-RPC getBlock [id] for each LEZ block checkpointTipId()+1 .. anchor+3 not in blocks/ yet",
        "pacing_s": prep::LEZ_PAUSE.as_secs_f64(),
        "timeout_s": prep::LEZ_TIMEOUT.as_secs(),
        "when": "after the pick",
    }));
    let s = |p: &Option<std::path::PathBuf>| p.as_ref().map(|p| p.display().to_string());
    calls.push(json!({
        "runs": [
            format!("{} scan --dir <blocks> --from <CT+1> --to <anchor+3>", s(&cfg.as_ref().map(|c| c.outbound_host.clone())).unwrap_or_default()),
            format!("{} update --state <states/CT.bin> --dir <blocks> --to <anchor> --witness <w.bin> --out <u>{}", s(&cfg.as_ref().map(|c| c.l1sig.clone())).unwrap_or_default(),
                if cfg.as_ref().is_some_and(|c| c.elf.is_some()) { " --elf <elf> --image-id 0x<UPDATE_IMAGE_ID()>" } else { "" }),
            format!("{} update --failsafe --no-exec --dir <blocks> --state <states/CT.bin> --to <anchor> --out <uh>", s(&cfg.as_ref().map(|c| c.outbound_host.clone())).unwrap_or_default()),
        ],
        "timeout_s": cfg.as_ref().map(|c| c.step_timeout.as_secs()),
        "never": "--prove, a shell, a key, a send",
        "when": "after the LEZ reads",
    }));
    let start = job_cfg.as_ref().and_then(|j| j.start_msg.clone()).map(|m| json!({"msg": m.msg, "slot": m.slot}));
    json!({
        "ok": true,
        "job": JOB_OUTBOUND_PREP,
        "configured": cfg.is_some(),
        "chain_id": chain_id,
        "interval_s": interval_s,
        "next_tick": next_tick,
        "busy": busy,
        "gate": gate_addr,
        "node_url": cfg.as_ref().map(|c| c.node_url.clone()),
        "lez_rpc": cfg.as_ref().map(|c| c.lez_rpc.clone()),
        "outbound_host": s(&cfg.as_ref().map(|c| c.outbound_host.clone())),
        "l1sig": s(&cfg.as_ref().map(|c| c.l1sig.clone())),
        "elf": s(&cfg.as_ref().and_then(|c| c.elf.clone())),
        "genesis": job_cfg.as_ref().and_then(|j| j.genesis.clone()),
        "eth_finality": finality.to_json(),
        "start_slot": cfg.as_ref().and_then(|c| c.start_slot),
        "start_msg": start,
        "cover": cfg.as_ref().and_then(|c| c.cover),
        "min_hours": cfg.as_ref().map(|c| c.min_hours),
        "folder": folder.map(|d| d.display().to_string()),
        "checkpoint_tip_seen": state.tip,
        "anchors_known": state.anchors.len(),
        "prepared_once": state.prepared_once.unwrap_or(false),
        "ready": ready,
        "calls": calls,
    })
    .to_string()
}

/// One watch tick (no lock held across its calls).
fn run_watch_tick(inner: &OperatorInner, stop: &AtomicBool) -> WatchRun {
    let (cfg, chain_id, dir) = {
        let st = inner.state.lock().unwrap();
        (
            st.config.jobs.get(JOB_OUTBOUND_WATCH).and_then(JobConfig::watch),
            st.config.chain_id,
            st.persistence_dir.clone(),
        )
    };
    let Some(cfg) = cfg else { return WatchRun::NotConfigured };
    let Some(dir) = dir else { return WatchRun::NoFolder };
    let rpc = JobGate { inner, chain_id, job: JOB_OUTBOUND_WATCH };
    let node = JobNode {
        deps: inner.deps.as_ref(),
        url: cfg.node_url.clone(),
    };
    let gap = Duration::from_millis(inner.node_gap_ms.load(Ordering::SeqCst));
    let pause = Duration::from_millis(inner.gate_pause_ms.load(Ordering::SeqCst));
    let mut l1 = HttpL1::new(&node, stop, gap);
    let now = i64::try_from(inner.clock.now_ms() / 1_000).unwrap_or(i64::MAX);
    match watch::tick(&dir.join(WATCH_DIR), &cfg, &rpc, TickSource::Node(&mut l1), now, stop, pause) {
        Ok(r) => WatchRun::Done(r),
        Err(_) => WatchRun::Stopped,
    }
}

/// A tick that could not do its work (beyond what it found): the gate unread, the check in error, the start unknown.
fn watch_error(r: &TickResult) -> Option<JobError> {
    let code = if r.line.contains("ERROR reading the gate") {
        "gate_read_error"
    } else if r.status.get("check_exit").and_then(Value::as_i64) == Some(2) {
        "check_error"
    } else if r.line.contains("cannot watch the pending update") {
        "start_unknown"
    } else {
        return None;
    };
    Some(JobError {
        code: code.to_string(),
        message: r.line.clone(),
    })
}

/// outbound_watch's plan: its settings, what it knows, and what a tick reads (calling nothing).
fn plan_watch(inner: &OperatorInner) -> String {
    use crate::outbound::{abi, gate, http, node};
    let (job_cfg, chain_id, dir, interval_s, next_tick, busy) = {
        let st = inner.state.lock().unwrap();
        let rt = &st.jobs[JOB_OUTBOUND_WATCH];
        (
            st.config.jobs.get(JOB_OUTBOUND_WATCH).cloned(),
            st.config.chain_id,
            st.persistence_dir.clone().map(|d| d.join(WATCH_DIR)),
            rt.status.interval_s,
            rt.status.ticks.saturating_add(1),
            rt.busy,
        )
    };
    let cfg = job_cfg.as_ref().and_then(JobConfig::watch);
    let state = dir.as_deref().map(watch::load_state).unwrap_or_default();
    let raw = |method: &str, params: Value, timeout: Duration, when: &str| {
        json!({
            "module": "eth_rpc_module", "method": "raw_rpc",
            "args": {"chain_id": chain_id, "method": method, "params": params},
            "timeout_s": timeout.as_secs(), "when": when,
        })
    };
    let call = |sel: &str, what: &str, when: &str| {
        raw("eth_call", json!([{"to": cfg.as_ref().map(|c| c.gate.clone()), "data": format!("0x{sel}")}, "<the finality block>"]),
            gate::CALL_TIMEOUT, &format!("{what}; {when}"))
    };
    let finality = cfg.as_ref().map(|c| c.eth_finality).unwrap_or_default();
    let mut calls = vec![json!({
        "module": "eth_rpc_module", "method": "init_defaults", "args": {}, "timeout_s": DEP_TIMEOUT_S,
        "when": if inner.eth_init.done() { "done in this process" } else { "once per process, before the first eth call" },
    })];
    calls.push(match finality {
        gate::Finality::Finalized => raw("eth_getBlockByNumber", json!(["finalized", false]), gate::CALL_TIMEOUT, "every tick, and again after the node read: the block the reads are made at"),
        gate::Finality::BelowLatest(n) => raw("eth_blockNumber", json!([]), gate::CALL_TIMEOUT, &format!("every tick, and again after the node read: {n} blocks below it is the block the reads are made at")),
    });
    for (sel, what) in [
        (abi::SEL_PENDING, "pending()"),
        (abi::SEL_CONTEST_WINDOW, "CONTEST_WINDOW()"),
        (abi::SEL_TIP, "checkpointTipId()"),
        (abi::SEL_HALTED, "halted()"),
        (abi::SEL_DISPUTE, "dispute()"),
    ] {
        calls.push(call(sel, what, "every tick"));
    }
    let lookback = cfg.as_ref().map_or(crate::config::DEFAULT_LOOKBACK_BLOCKS, |c| c.lookback_blocks);
    calls.push(raw(
        "eth_getLogs",
        json!([{"address": cfg.as_ref().map(|c| c.gate.clone()), "topics": [format!("0x{}", abi::TOPIC_ACCEPTED)], "fromBlock": "...", "toBlock": "..."}]),
        gate::LOGS_TIMEOUT,
        &format!("with a pending update whose submit is not known yet: spans of {} blocks back {lookback} blocks, until the submit is found (kept after)", gate::LOG_SPAN),
    ));
    for (sel, what) in [(abi::SEL_PENDING, "pending()"), (abi::SEL_CONTEST_WINDOW, "CONTEST_WINDOW()"), (abi::SEL_KEYS, "committeeKeys()"), (abi::SEL_CHANNEL, "CHANNEL_ID()"), (abi::SEL_ERA, "era()")] {
        calls.push(call(sel, what, "with a pending update: the check"));
    }
    calls.push(raw("eth_getTransactionByHash", json!(["<the submit>"]), gate::CALL_TIMEOUT, "with a pending update: the submit's run"));
    calls.push(json!({"module": "eth_rpc_module", "method": "raw_rpc", "args": {"method": "eth_call", "what": "ejected(key), epoch(), alarmEpoch(key)"},
        "timeout_s": gate::CALL_TIMEOUT.as_secs(), "when": "with a pending update: for each conflicting post found"}));
    calls.push(call(abi::SEL_DISPUTE, "dispute()", "with a pending update: the check"));
    calls.push(json!({
        "node": cfg.as_ref().map(|c| c.node_url.clone()),
        "gets": [
            "/cryptarchia/info",
            format!("/cryptarchia/headers?from=<tip>&to=<LIB> (paged, at most {} pages)", node::MAX_HEADER_PAGES),
            "/cryptarchia/blocks/<id> for every block from the LIB to the tip (about 1,000 on the public testnet)",
            format!("/cryptarchia/blocks?slot_from=A&slot_to=B: windows of {} slots from the start parent post's slot up to the LIB", node::WINDOW),
            "/channel/<the gate's CHANNEL_ID>",
        ],
        "pacing_s": inner.node_gap_ms.load(Ordering::SeqCst) as f64 / 1000.0,
        "get_timeout_s": http::GET_TIMEOUT.as_secs(),
        "when": "with a pending update whose start parent post's slot is known",
    }));
    let start = cfg.as_ref().and_then(|c| c.start_msg.clone()).map(|(m, s)| json!({"msg": m, "slot": s}));
    json!({
        "ok": true,
        "job": JOB_OUTBOUND_WATCH,
        "configured": cfg.is_some(),
        "chain_id": chain_id,
        "interval_s": interval_s,
        "next_tick": next_tick,
        "busy": busy,
        "gate": cfg.as_ref().map(|c| c.gate.clone()),
        "node_url": cfg.as_ref().map(|c| c.node_url.clone()),
        "eth_finality": finality.to_json(),
        "start_slot": cfg.as_ref().and_then(|c| c.start_slot),
        "start_msg": start,
        "page_hours": cfg.as_ref().map(|c| c.page_hours),
        "stale_hours": cfg.as_ref().map(|c| c.stale_hours),
        "lookback_blocks": lookback,
        "folder": dir.map(|d| d.display().to_string()),
        "anchors_known": state.anchors.len(),
        "last_level": state.level.map(|l| l.as_str()),
        "calls": calls,
    })
    .to_string()
}

/// One `eth_rpc_module` call of `job`, with `init_defaults` before it when it is needed (see [`crate::ethinit`]).
/// Holds no lock: the state lock is never held across a module call.
fn eth_call<T>(inner: &OperatorInner, job: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let log = |r: &Result<String, String>| {
        let now_ms = inner.clock.now_ms();
        match r {
            Ok(raw) if crate::ethinit::init_ok(r) => {
                let answer = serde_json::from_str::<Value>(raw).unwrap_or(Value::Null);
                inner
                    .logger
                    .log(now_ms, job, "info", "eth_init_defaults", json!({"ok": true, "answer": answer}));
            }
            Ok(raw) => inner.logger.log(
                now_ms,
                job,
                "warn",
                "eth_init_defaults",
                json!({"ok": false, "answer": raw.chars().take(300).collect::<String>()}),
            ),
            Err(e) => inner
                .logger
                .log(now_ms, job, "warn", "eth_init_defaults", json!({"ok": false, "error": e})),
        }
    };
    inner.eth_init.call(inner.deps.as_ref(), &log, f)
}

/// Interpret `eth_rpc_module` JSON payloads with `"ok": false` as errors while
/// accepting both plain strings (e.g. `"0x1234"`) and `{"ok": true, ...}` envelopes.
fn normalize_eth_result(res: Result<String, String>) -> Result<String, String> {
    match res {
        Err(e) => Err(e),
        Ok(raw) => {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                if map.get("ok").and_then(Value::as_bool) == Some(false) {
                    let msg = map
                        .get("error")
                        .or_else(|| map.get("message"))
                        .and_then(|v| v.as_str().map(str::to_string).or_else(|| Some(v.to_string())))
                        .unwrap_or_else(|| raw.clone());
                    return Err(msg);
                }
            }
            Ok(raw)
        }
    }
}

fn apply_config_locked(st: &mut OperatorState, cfg: OperatorConfig) {
    for (name, job_cfg) in &cfg.jobs {
        if let Some(rt) = st.jobs.get_mut(name) {
            rt.status.interval_s = job_cfg.interval_s;
        }
    }
    st.config = cfg;
}

fn active_job_names(inner: &OperatorInner) -> Vec<String> {
    let st = inner.state.lock().unwrap();
    st.jobs
        .iter()
        .filter(|(_, rt)| rt.active || rt.oneshot_stop.is_some())
        .map(|(name, _)| name.clone())
        .collect()
}

fn build_status_snapshot(inner: &OperatorInner) -> OperatorStatus {
    let now_ms = inner.clock.now_ms();
    let st = inner.state.lock().unwrap();
    let jobs = st
        .jobs
        .iter()
        .map(|(k, rt)| (k.clone(), rt.status.clone()))
        .collect();
    OperatorStatus {
        ok: true,
        chain_id: st.config.chain_id,
        password_file_set: st.config.password_file_set(),
        updated_at: format_rfc3339_ms(now_ms),
        jobs,
    }
}

fn persist_status(inner: &OperatorInner) {
    let _io = inner.io_lock.lock().unwrap();
    let dir_opt = inner.state.lock().unwrap().persistence_dir.clone();
    let Some(dir) = dir_opt else { return };
    let snapshot = build_status_snapshot(inner);
    let _ = write_status_to_dir(&dir, &snapshot);
}

fn err_json(code: &str, message: &str) -> String {
    json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CONFIG_FILE_NAME;
    use crate::log::{LOG_FILE_NAME, LOG_OLD_FILE_NAME};
    use crate::status::STATUS_FILE_NAME;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::time::Instant;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEST_DIR_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "lez_bridge_op_jobs_{label}_{}_{}",
            std::process::id(),
            n
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct MockDeps {
        eth_res: Mutex<Result<String, String>>,
        lez_res: Mutex<Result<i64, String>>,
        eth_calls: AtomicUsize,
        lez_calls: AtomicUsize,
    }

    impl MockDeps {
        fn new(eth: Result<String, String>, lez: Result<i64, String>) -> Self {
            Self {
                eth_res: Mutex::new(eth),
                lez_res: Mutex::new(lez),
                eth_calls: AtomicUsize::new(0),
                lez_calls: AtomicUsize::new(0),
            }
        }

        fn set_eth(&self, res: Result<String, String>) {
            *self.eth_res.lock().unwrap() = res;
        }

        fn set_lez(&self, res: Result<i64, String>) {
            *self.lez_res.lock().unwrap() = res;
        }
    }

    impl Deps for MockDeps {
        fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
            self.eth_calls.fetch_add(1, Ordering::SeqCst);
            self.eth_res.lock().unwrap().clone()
        }

        fn lez_height(&self) -> Result<i64, String> {
            self.lez_calls.fetch_add(1, Ordering::SeqCst);
            self.lez_res.lock().unwrap().clone()
        }
    }

    #[derive(Default)]
    struct RecordingEvents {
        job_states: Mutex<Vec<(String, String)>>,
        steps_done: Mutex<Vec<(String, String)>>,
        alarms: Mutex<Vec<(String, String, String)>>,
    }

    impl EventSink for RecordingEvents {
        fn job_state(&self, job: &str, state: &str) {
            self.job_states
                .lock()
                .unwrap()
                .push((job.to_string(), state.to_string()));
        }

        fn step_done(&self, job: &str, detail: &str) {
            self.steps_done
                .lock()
                .unwrap()
                .push((job.to_string(), detail.to_string()));
        }

        fn alarm(&self, job: &str, level: &str, message: &str) {
            self.alarms.lock().unwrap().push((
                job.to_string(),
                level.to_string(),
                message.to_string(),
            ));
        }
    }

    fn wait_until(timeout: Duration, pred: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        pred()
    }

    #[test]
    fn start_running_stop_stopped_and_refuse_second_start() {
        let dir = temp_dir("lifecycle");
        let deps = Arc::new(MockDeps::new(Ok("0x1".into()), Ok(42)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(Some(dir.clone()), 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps,
            Arc::new(SystemClock),
            events.clone(),
            Some(dir.clone()),
            logger,
        );

        let cfg_res: Value = serde_json::from_str(
            &op.configure(r#"{"chain_id": 11155111, "jobs": {"noop": {"interval_s": 1}, "probe": {"interval_s": 30}}}"#),
        )
        .unwrap();
        assert_eq!(cfg_res["ok"], true);

        // Start noop.
        let start1: Value = serde_json::from_str(&op.start("noop")).unwrap();
        assert_eq!(start1["ok"], true);
        assert_eq!(start1["state"], "running");

        // Second start of running job must be refused.
        let start2: Value = serde_json::from_str(&op.start("noop")).unwrap();
        assert_eq!(start2["ok"], false);
        assert_eq!(start2["error"]["code"], "already_running");

        // Wait for at least one tick.
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["noop"].ticks >= 1
        }));
        let st = op.status_snapshot();
        assert_eq!(st.jobs["noop"].state, JobState::Running);
        assert_eq!(st.jobs["noop"].last_step.as_ref().unwrap().detail["tick"], 1);
        assert!(st.jobs["noop"].next_run.is_some());

        // Stop noop: returns immediately with "stopping".
        let stop_res: Value = serde_json::from_str(&op.stop("noop")).unwrap();
        assert_eq!(stop_res["ok"], true);
        assert_eq!(stop_res["state"], "stopping");

        // Detached thread transitions to "stopped".
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["noop"].state == JobState::Stopped
        }));
        let st_after = op.status_snapshot();
        assert_eq!(st_after.jobs["noop"].state, JobState::Stopped);
        assert!(st_after.jobs["noop"].next_run.is_none());

        // Events observed: running -> stopping -> stopped.
        let states = events.job_states.lock().unwrap().clone();
        assert_eq!(
            states,
            vec![
                ("noop".to_string(), "running".to_string()),
                ("noop".to_string(), "stopping".to_string()),
                ("noop".to_string(), "stopped".to_string()),
            ]
        );
        assert!(!events.steps_done.lock().unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_records_ok_and_error_results_from_stand_in() {
        let dir = temp_dir("probe_results");
        let deps = Arc::new(MockDeps::new(
            Ok(r#"{"ok":true,"result":"0xbd32cf","route":"direct"}"#.into()),
            Ok(1234),
        ));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(Some(dir.clone()), 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps.clone(),
            Arc::new(SystemClock),
            events.clone(),
            Some(dir.clone()),
            logger,
        );

        // 1) Both ok.
        let r1: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r1["ok"], true);
        assert_eq!(r1["tick"], 1);
        assert_eq!(r1["detail"]["eth"]["ok"], true);
        assert_eq!(r1["detail"]["lez"]["ok"], true);
        assert_eq!(r1["detail"]["lez"]["height"], 1234);
        assert!(op.status_snapshot().jobs["probe"].last_error.is_none());
        assert!(events.alarms.lock().unwrap().is_empty());

        // 2) Eth IPC error, LEZ ok.
        deps.set_eth(Err("rpc timeout".into()));
        let r2: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r2["ok"], false);
        assert_eq!(r2["error"]["code"], "eth_rpc_error");
        assert_eq!(r2["detail"]["eth"]["ok"], false);
        assert_eq!(r2["detail"]["eth"]["error"], "rpc timeout");
        assert_eq!(r2["detail"]["lez"]["ok"], true);
        let st2 = op.status_snapshot();
        assert_eq!(
            st2.jobs["probe"].last_error.as_ref().unwrap().code,
            "eth_rpc_error"
        );
        assert_eq!(events.alarms.lock().unwrap().len(), 1);

        // 3) Eth ok, LEZ error.
        deps.set_eth(Ok("0x10".into()));
        deps.set_lez(Err("lez_core not loaded".into()));
        let r3: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r3["ok"], false);
        assert_eq!(r3["error"]["code"], "lez_core_error");
        assert_eq!(r3["detail"]["lez"]["ok"], false);
        assert_eq!(events.alarms.lock().unwrap().len(), 2);

        // 4) Both error (including eth JSON envelope {"ok": false}).
        deps.set_eth(Ok(r#"{"ok":false,"error":"upstream 503"}"#.into()));
        let r4: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r4["ok"], false);
        assert_eq!(r4["error"]["code"], "probe_error");
        assert!(r4["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upstream 503"));

        // 5) Recovery clears last_error.
        deps.set_eth(Ok("0x11".into()));
        deps.set_lez(Ok(1235));
        let r5: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r5["ok"], true);
        assert!(op.status_snapshot().jobs["probe"].last_error.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_once_and_plan_behave_without_starting_loop_or_calling_deps() {
        let deps = Arc::new(MockDeps::new(Ok("0xabc".into()), Ok(77)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps.clone(),
            Arc::new(SystemClock),
            events,
            None,
            logger,
        );

        // plan calls nothing.
        let p_noop: Value = serde_json::from_str(&op.plan("noop")).unwrap();
        assert_eq!(p_noop["ok"], true);
        assert_eq!(p_noop["job"], "noop");
        assert_eq!(p_noop["next_tick"], 1);
        assert_eq!(p_noop["calls"].as_array().unwrap().len(), 0);

        let p_probe: Value = serde_json::from_str(&op.plan("probe")).unwrap();
        assert_eq!(p_probe["ok"], true);
        assert_eq!(p_probe["job"], "probe");
        assert_eq!(p_probe["chain_id"], 11155111);
        assert_eq!(p_probe["calls"].as_array().unwrap().len(), 2);
        assert_eq!(p_probe["calls"][0]["module"], "eth_rpc_module");
        assert_eq!(p_probe["calls"][0]["method"], "block_number");
        assert_eq!(p_probe["calls"][0]["timeout_s"], 8);
        assert_eq!(p_probe["calls"][1]["module"], "lez_core");
        assert_eq!(p_probe["calls"][1]["method"], "get_current_block_height");
        assert_eq!(deps.eth_calls.load(Ordering::SeqCst), 0);
        assert_eq!(deps.lez_calls.load(Ordering::SeqCst), 0);

        // run_once executes one tick without starting the loop.
        let r_noop: Value = serde_json::from_str(&op.run_once("noop")).unwrap();
        assert_eq!(r_noop["ok"], true);
        assert_eq!(r_noop["detail"]["tick"], 1);
        assert_eq!(op.status_snapshot().jobs["noop"].state, JobState::Stopped);
        assert_eq!(op.status_snapshot().jobs["noop"].ticks, 1);

        let r_probe: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r_probe["ok"], true);
        assert_eq!(op.status_snapshot().jobs["probe"].state, JobState::Stopped);
        assert_eq!(deps.eth_calls.load(Ordering::SeqCst), 1);
        assert_eq!(deps.lez_calls.load(Ordering::SeqCst), 1);

        // Unknown job refused everywhere.
        for resp in [
            op.start("bogus"),
            op.stop("bogus"),
            op.run_once("bogus"),
            op.plan("bogus"),
        ] {
            let v: Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(v["ok"], false);
            assert_eq!(v["error"]["code"], "unknown_job");
        }
    }

    #[test]
    fn unload_wait_gives_up_after_two_seconds_when_thread_never_reports() {
        struct StuckDeps {
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }
        impl Deps for StuckDeps {
            fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
                self.entered.store(true, Ordering::SeqCst);
                while !self.release.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok("0x0".into())
            }
            fn lez_height(&self) -> Result<i64, String> {
                Ok(0)
            }
        }

        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let deps = Arc::new(StuckDeps {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(deps, Arc::new(SystemClock), events, None, logger);

        let start: Value = serde_json::from_str(&op.start("probe")).unwrap();
        assert_eq!(start["ok"], true);

        // Wait until the job thread is stuck inside eth_block.
        assert!(wait_until(Duration::from_secs(2), || {
            entered.load(Ordering::SeqCst)
        }));

        let t0 = Instant::now();
        let all_stopped = op.shutdown();
        let elapsed = t0.elapsed();

        assert!(!all_stopped, "shutdown must report timeout when thread stays stuck");
        assert!(
            elapsed >= Duration::from_millis(1_900),
            "shutdown returned too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(3_500),
            "shutdown waited too long: {elapsed:?}"
        );

        // Unblock thread so the test process exits cleanly.
        release.store(true, Ordering::SeqCst);
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["probe"].state == JobState::Stopped
        }));
    }

    #[test]
    fn unload_wait_returns_promptly_when_jobs_stop_cleanly() {
        let deps = Arc::new(MockDeps::new(Ok("0x1".into()), Ok(1)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(deps, Arc::new(SystemClock), events, None, logger);

        let _: Value = serde_json::from_str(&op.start("noop")).unwrap();
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["noop"].ticks >= 1
        }));

        let t0 = Instant::now();
        assert!(op.shutdown());
        assert!(t0.elapsed() < Duration::from_millis(1_000));
        assert_eq!(op.status_snapshot().jobs["noop"].state, JobState::Stopped);
    }

    #[test]
    fn status_json_shape_and_config_reload_from_persistence_dir() {
        let dir = temp_dir("persist_shape");
        let deps = Arc::new(MockDeps::new(Ok("0x5".into()), Ok(99)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(Some(dir.clone()), 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps.clone(),
            Arc::new(SystemClock),
            events.clone(),
            Some(dir.clone()),
            logger,
        );

        let cfg = r#"{"chain_id": 1, "jobs": {"noop": {"interval_s": 7}, "probe": {"interval_s": 60}}}"#;
        let res: Value = serde_json::from_str(&op.configure(cfg)).unwrap();
        assert_eq!(res["ok"], true);
        let _ = op.run_once("probe");

        let status_str = op.status();
        let status_val: Value = serde_json::from_str(&status_str).unwrap();
        assert_eq!(status_val["ok"], true);
        assert_eq!(status_val["chain_id"], 1);
        assert_eq!(status_val["password_file_set"], false);
        assert!(status_val["updated_at"].as_str().unwrap().ends_with('Z'));

        for name in ["noop", "probe"] {
            let job = &status_val["jobs"][name];
            assert!(job.get("state").is_some());
            assert!(job.get("interval_s").is_some());
            assert!(job.get("ticks").is_some());
            assert!(job.get("last_step").is_some());
            assert!(job.get("next_run").is_some());
            assert!(job.get("last_error").is_some());
        }
        assert!(status_val["jobs"]["probe"]["last_step"]["time"]
            .as_str()
            .unwrap()
            .ends_with('Z'));
        assert_eq!(status_val["jobs"]["probe"]["last_step"]["detail"]["tick"], 1);

        // status.json and config.json both written on disk.
        let disk_status: Value =
            serde_json::from_str(&fs::read_to_string(dir.join(STATUS_FILE_NAME)).unwrap()).unwrap();
        assert_eq!(disk_status["chain_id"], 1);
        assert_eq!(disk_status["jobs"]["probe"]["ticks"], 1);
        assert!(dir.join(CONFIG_FILE_NAME).exists());

        // New instance attaching to same persistence dir reloads config.json.
        let logger2 = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op2 = Operator::with_logger(deps, Arc::new(SystemClock), events, None, logger2);
        op2.set_persistence_dir(dir.clone());
        let st2 = op2.status_snapshot();
        assert_eq!(st2.chain_id, 1);
        assert_eq!(st2.jobs["noop"].interval_s, 7);
        assert_eq!(st2.jobs["probe"].interval_s, 60);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autostart_starts_the_marked_jobs_when_a_stored_config_loads() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("autostart");
        let pw = dir.join("op.pw");
        fs::write(&pw, "x").unwrap();
        fs::set_permissions(&pw, fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = json!({"chain_id": 1, "password_file": pw.to_str().unwrap(),
            "jobs": {"noop": {"interval_s": 1, "autostart": true}, "probe": {"interval_s": 30}}})
        .to_string();
        let deps = Arc::new(MockDeps::new(Ok("0x5".into()), Ok(9)));
        {
            // configure alone starts nothing
            let events = Arc::new(RecordingEvents::default());
            let op = Operator::new(deps.clone(), Arc::new(SystemClock), events.clone(), Some(dir.clone()));
            assert_eq!(serde_json::from_str::<Value>(&op.configure(&cfg)).unwrap()["ok"], true);
            assert_eq!(op.status_snapshot().jobs["noop"].state, JobState::Stopped);
            assert!(events.job_states.lock().unwrap().is_empty());
        }
        // the module loads again and finds the stored config: noop starts, probe does not
        let events = Arc::new(RecordingEvents::default());
        let op = Operator::new(deps.clone(), Arc::new(SystemClock), events.clone(), Some(dir.clone()));
        let st = op.status_snapshot();
        assert_eq!(st.jobs["noop"].state, JobState::Running);
        assert_eq!(st.jobs["probe"].state, JobState::Stopped);
        assert_eq!(events.job_states.lock().unwrap().first().cloned(), Some(("noop".to_string(), "running".to_string())));
        let log = fs::read_to_string(dir.join(LOG_FILE_NAME)).unwrap();
        assert!(log.lines().any(|l| l.contains("\"event\":\"autostart\"") && l.contains("\"job\":\"noop\"")), "{log}");
        assert!(op.shutdown());
        // a password file others can read: the stored config is refused, so nothing starts
        fs::set_permissions(&pw, fs::Permissions::from_mode(0o644)).unwrap();
        let events = Arc::new(RecordingEvents::default());
        let op = Operator::new(deps, Arc::new(SystemClock), events.clone(), Some(dir.clone()));
        assert_eq!(op.status_snapshot().jobs["noop"].state, JobState::Stopped);
        assert_eq!(op.status_snapshot().chain_id, crate::config::DEFAULT_CHAIN_ID);
        let alarms = events.alarms.lock().unwrap().clone();
        assert!(alarms.iter().any(|(j, _, m)| j == "operator" && m.contains("chmod 600")), "{alarms:?}");
        // and configure refuses it too
        let r: Value = serde_json::from_str(&op.configure(&cfg)).unwrap();
        assert_eq!(r["error"]["code"], "invalid_config");
        assert!(r["error"]["message"].as_str().unwrap().contains("mode 0644"), "{r}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn password_file_content_never_appears_in_logs_status_config_or_events() {
        let dir = temp_dir("pw_secret");
        let pw_path = dir.join("operator.secret");
        let marker = "LEZ_OP_SECRET_MARKER_DO_NOT_LEAK_77419";
        fs::write(&pw_path, format!("{marker}\n")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&pw_path, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let deps = Arc::new(MockDeps::new(Ok("0xbeef".into()), Ok(555)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(Some(dir.clone()), 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps,
            Arc::new(SystemClock),
            events.clone(),
            Some(dir.clone()),
            logger,
        );

        let cfg_json = json!({
            "chain_id": 11155111,
            "jobs": {
                "noop": {"interval_s": 1},
                "probe": {"interval_s": 30}
            },
            "password_file": pw_path.to_str().unwrap(),
        })
        .to_string();

        let cfg_resp = op.configure(&cfg_json);
        let status_resp = op.status();
        let plan_resp = op.plan("probe");
        let run_noop_resp = op.run_once("noop");
        let run_probe_resp = op.run_once("probe");
        let start_resp = op.start("noop");
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["noop"].ticks >= 2
        }));
        let stop_resp = op.stop("noop");
        assert!(op.shutdown());

        // Status reports only whether password_file is set.
        let status_val: Value = serde_json::from_str(&status_resp).unwrap();
        assert_eq!(status_val["password_file_set"], true);
        assert!(status_val.get("password_file").is_none());

        // No method return contains the secret marker.
        for resp in [
            &cfg_resp,
            &status_resp,
            &plan_resp,
            &run_noop_resp,
            &run_probe_resp,
            &start_resp,
            &stop_resp,
        ] {
            assert!(!resp.contains(marker), "marker leaked in response: {resp}");
        }

        // No on-disk log, status, or config file contains the secret marker.
        for fname in [LOG_FILE_NAME, LOG_OLD_FILE_NAME, STATUS_FILE_NAME, CONFIG_FILE_NAME] {
            let p = dir.join(fname);
            if p.exists() {
                let text = fs::read_to_string(&p).unwrap();
                assert!(!text.contains(marker), "marker leaked in {fname}");
            }
        }

        // No emitted event contains the secret marker.
        for (_, s) in events.job_states.lock().unwrap().iter() {
            assert!(!s.contains(marker));
        }
        for (_, d) in events.steps_done.lock().unwrap().iter() {
            assert!(!d.contains(marker));
        }
        for (_, _, m) in events.alarms.lock().unwrap().iter() {
            assert!(!m.contains(marker));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_configure_preserves_existing_config_on_disk_and_in_memory() {
        let dir = temp_dir("preserve_cfg");
        let deps = Arc::new(MockDeps::new(Ok("0x1".into()), Ok(1)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(Some(dir.clone()), 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps,
            Arc::new(SystemClock),
            events,
            Some(dir.clone()),
            logger,
        );

        let ok_res: Value = serde_json::from_str(
            &op.configure(r#"{"chain_id": 10, "jobs": {"noop": {"interval_s": 12}, "probe": {"interval_s": 45}}}"#),
        )
        .unwrap();
        assert_eq!(ok_res["ok"], true);

        let bad_res: Value = serde_json::from_str(
            &op.configure(r#"{"chain_id": 10, "unknown_key": true}"#),
        )
        .unwrap();
        assert_eq!(bad_res["ok"], false);
        assert_eq!(bad_res["error"]["code"], "invalid_config");

        let st = op.status_snapshot();
        assert_eq!(st.chain_id, 10);
        assert_eq!(st.jobs["noop"].interval_s, 12);
        assert_eq!(st.jobs["probe"].interval_s, 45);

        let disk_cfg = OperatorConfig::load_from_dir(&dir).unwrap().unwrap();
        assert_eq!(disk_cfg.chain_id, 10);
        assert_eq!(disk_cfg.interval_s("noop"), Some(12));
        assert_eq!(disk_cfg.interval_s("probe"), Some(45));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_loop_records_ok_and_error_ticks_and_stops_cleanly() {
        let deps = Arc::new(MockDeps::new(Ok("0x100".into()), Ok(500)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps.clone(),
            Arc::new(SystemClock),
            events.clone(),
            None,
            logger,
        );

        let _: Value = serde_json::from_str(
            &op.configure(r#"{"chain_id": 11155111, "jobs": {"noop": {"interval_s": 5}, "probe": {"interval_s": 1}}}"#),
        )
        .unwrap();

        let start: Value = serde_json::from_str(&op.start("probe")).unwrap();
        assert_eq!(start["ok"], true);
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["probe"].ticks >= 1
        }));
        assert!(op.status_snapshot().jobs["probe"].last_error.is_none());

        deps.set_eth(Err("rpc down".into()));
        assert!(wait_until(Duration::from_secs(3), || {
            op.status_snapshot()
                .jobs["probe"]
                .last_error
                .as_ref()
                .map(|e| e.code.as_str())
                == Some("eth_rpc_error")
        }));
        assert_eq!(op.status_snapshot().jobs["probe"].state, JobState::Running);

        let stop: Value = serde_json::from_str(&op.stop("probe")).unwrap();
        assert_eq!(stop["state"], "stopping");
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["probe"].state == JobState::Stopped
        }));
    }

    #[test]
    fn panicking_job_transitions_to_error_and_can_be_restarted() {
        struct PanicOnceDeps {
            should_panic: AtomicBool,
        }
        impl Deps for PanicOnceDeps {
            fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
                if self.should_panic.swap(false, Ordering::SeqCst) {
                    panic!("simulated dep panic");
                }
                Ok("0x2".into())
            }
            fn lez_height(&self) -> Result<i64, String> {
                Ok(2)
            }
        }

        let deps = Arc::new(PanicOnceDeps {
            should_panic: AtomicBool::new(true),
        });
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(deps, Arc::new(SystemClock), events.clone(), None, logger);

        let _: Value = serde_json::from_str(&op.start("probe")).unwrap();
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["probe"].state == JobState::Error
        }));
        let st = op.status_snapshot();
        assert_eq!(
            st.jobs["probe"].last_error.as_ref().unwrap().code,
            "job_panicked"
        );
        assert!(st.jobs["probe"].next_run.is_none());

        // Job can be restarted after Error state.
        let restart: Value = serde_json::from_str(&op.start("probe")).unwrap();
        assert_eq!(restart["ok"], true);
        assert!(wait_until(Duration::from_secs(2), || {
            op.status_snapshot().jobs["probe"].ticks >= 1
        }));
        assert!(op.shutdown());
    }

    #[test]
    fn fake_clock_drives_deterministic_timestamps_and_next_run() {
        struct FixedClock(AtomicU64);
        impl Clock for FixedClock {
            fn now_ms(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
            fn sleep(&self, dur: Duration) {
                self.0.fetch_add(dur.as_millis() as u64, Ordering::SeqCst);
            }
        }

        let clock = Arc::new(FixedClock(AtomicU64::new(1_797_984_000_000)));
        let deps = Arc::new(MockDeps::new(Ok("0x9".into()), Ok(9)));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(deps, clock.clone(), events, None, logger);

        let _ = op.run_once("noop");
        let st = op.status_snapshot();
        assert_eq!(st.updated_at, "2026-12-23T00:00:00.000Z");
        assert_eq!(
            st.jobs["noop"].last_step.as_ref().unwrap().time,
            "2026-12-23T00:00:00.000Z"
        );
    }

    #[test]
    fn the_probe_calls_init_defaults_once_and_again_after_the_module_was_not_loaded() {
        use crate::ethinit::tests::Recording;
        let deps = Arc::new(Recording::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(
            deps.clone(),
            Arc::new(SystemClock),
            Arc::new(RecordingEvents::default()),
            None,
            logger,
        );
        let _ = op.plan("probe");
        assert!(deps.calls.lock().unwrap().is_empty(), "plan calls nothing, init_defaults neither");
        for _ in 0..2 {
            let r: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
            assert_eq!(r["ok"], true, "{r}");
        }
        deps.eth
            .lock()
            .unwrap()
            .push(Err("PluginCallFailed: Module 'eth_rpc_module' is not loaded".into()));
        let r: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r["error"]["code"], "eth_rpc_error");
        let r: Value = serde_json::from_str(&op.run_once("probe")).unwrap();
        assert_eq!(r["ok"], true, "{r}");
        let calls = deps.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                "init_defaults", "block_number", "lez_height", "block_number", "lez_height", "block_number",
                "lez_height", "init_defaults", "block_number", "lez_height"
            ]
        );
    }

    // ---- outbound_watch in the runtime ----

    #[derive(Clone, Copy, PartialEq)]
    enum NodeMode {
        Unreachable,
        /// Every GET hangs until the stop flag is set.
        Hang,
        /// A long header list, answered at once (the walk's length is the 1 s pacing).
        Pages,
    }

    /// The gate of the Python tests' fakes (from agreement.json), and a node stand-in.
    struct WatchDeps {
        blobs: serde_json::Map<String, Value>,
        gate: Value,
        idle: AtomicBool,
        node: Mutex<NodeMode>,
        calls: Mutex<Vec<String>>,
        node_gets: AtomicUsize,
    }

    impl WatchDeps {
        fn new(node: NodeMode) -> Self {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/outbound_watch/agreement.json");
            let a: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            let case = a["cases"].as_array().unwrap().iter().find(|c| c["name"] == "ok_finds_the_submit_through_its_log").unwrap();
            Self {
                blobs: a["blobs"].as_object().unwrap().clone(),
                gate: case["gate"].clone(),
                idle: AtomicBool::new(false),
                node: Mutex::new(node),
                calls: Mutex::new(Vec::new()),
                node_gets: AtomicUsize::new(0),
            }
        }

        fn s(&self, k: &str) -> String {
            let v = self.gate[k].as_str().unwrap();
            self.blobs.get(v).and_then(Value::as_str).unwrap_or(v).to_string()
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Deps for WatchDeps {
        fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
            Ok("0x1".into())
        }

        fn lez_height(&self) -> Result<i64, String> {
            Ok(1)
        }

        fn eth_init_defaults(&self) -> Result<String, String> {
            self.calls.lock().unwrap().push("init_defaults".into());
            Ok(r#"{"ok":true,"applied":false,"seeded":{}}"#.into())
        }

        fn eth_raw_rpc(&self, chain_id: i64, method: &str, params_json: &str, _t: Duration) -> Result<String, String> {
            assert_eq!(chain_id, 11_155_111);
            self.calls.lock().unwrap().push(method.to_string());
            let p: Value = serde_json::from_str(params_json).unwrap();
            let w = |n: u64| format!("0x{n:064x}");
            let r = match method {
                "eth_getBlockByNumber" => json!({"number": "0x895440"}),
                "eth_blockNumber" => json!("0x895440"),
                "eth_call" => {
                    let data = p[0]["data"].as_str().unwrap();
                    json!(match &data[2..10] {
                        "e20ccec3" if self.idle.load(Ordering::SeqCst) => format!("0x{}", "0".repeat(64 * 14)),
                        "e20ccec3" => self.s("pending"),
                        "3cb39682" => self.s("window"),
                        "0b7b0291" => self.s("keys"),
                        "b0c0c514" => self.s("channel"),
                        "143e55e0" => self.s("era"),
                        "f240f7c3" => self.s("dispute"),
                        "900cf0cf" => self.s("epoch"),
                        "b4c10d75" => w(24_740),
                        "b9b8af0b" | "40b63b87" | "7555848a" => w(0),
                        other => panic!("selector {other}"),
                    })
                }
                "eth_getLogs" => {
                    let lo = u64::from_str_radix(p[0]["fromBlock"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                    let hi = u64::from_str_radix(p[0]["toBlock"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                    if lo <= 8_998_500 && 8_998_500 <= hi {
                        json!([{"data": format!("0x{}{}", self.s("log_digest"), "00".repeat(160)), "transactionHash": format!("0x{}", "7e".repeat(32))}])
                    } else {
                        json!([])
                    }
                }
                "eth_getTransactionByHash" => json!({"to": self.s("gate"), "input": self.s("tx_input")}),
                other => panic!("method {other}"),
            };
            Ok(json!({"ok": true, "result": r}).to_string())
        }

        fn node_get(&self, url: &str, path: &str, stop: &AtomicBool) -> Result<Value, String> {
            assert_eq!(url, "http://127.0.0.1:18080");
            self.node_gets.fetch_add(1, Ordering::SeqCst);
            match *self.node.lock().unwrap() {
                NodeMode::Unreachable => Err("connect 127.0.0.1:18080: Connection refused (os error 61)".into()),
                NodeMode::Hang => {
                    let t = Instant::now();
                    while !stop.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(30) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err("stopped".into())
                }
                NodeMode::Pages => {
                    let id = |n: usize| format!("{n:064x}");
                    if path == "/cryptarchia/info" {
                        return Ok(json!({"cryptarchia_info": {"tip": id(0), "lib": id(5000), "slot": 6_262_000, "lib_slot": 6_260_000}}));
                    }
                    let from = path.split("from=").nth(1).and_then(|r| r.split('&').next()).unwrap();
                    let i = usize::from_str_radix(from, 16).unwrap();
                    Ok(json!((i..(i + 512).min(5001)).map(id).collect::<Vec<_>>()))
                }
            }
        }
    }

    const WATCH_CFG: &str = r#"{"chain_id": 11155111, "jobs": {"outbound_watch": {"interval_s": 900,
        "gate": "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a", "node_url": "http://127.0.0.1:18080",
        "start_slot": 6258563, "eth_finality": {"below_latest": 0}}}}"#;

    fn watch_op(node: NodeMode, dir: &Path) -> (Operator, Arc<WatchDeps>, Arc<RecordingEvents>) {
        let deps = Arc::new(WatchDeps::new(node));
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(deps.clone(), Arc::new(SystemClock), events.clone(), Some(dir.to_path_buf()), logger);
        op.set_watch_pacing(Duration::ZERO, Duration::from_millis(20));
        (op, deps, events)
    }

    fn not_busy(op: &Operator) -> bool {
        op.inner.state.lock().unwrap().jobs["outbound_watch"].oneshot_stop.is_none()
    }

    #[test]
    fn outbound_watch_refuses_to_run_unconfigured_and_plans_without_calls() {
        let dir = temp_dir("watch_unconf");
        let (op, deps, _) = watch_op(NodeMode::Unreachable, &dir);
        for r in [op.start("outbound_watch"), op.run_once("outbound_watch")] {
            let v: Value = serde_json::from_str(&r).unwrap();
            assert_eq!(v["error"]["code"], "not_configured", "{v}");
        }
        let plan: Value = serde_json::from_str(&op.plan("outbound_watch")).unwrap();
        assert_eq!((plan["ok"].clone(), plan["configured"].clone()), (json!(true), json!(false)));
        assert_eq!(serde_json::from_str::<Value>(&op.configure(WATCH_CFG)).unwrap()["ok"], true);
        let plan: Value = serde_json::from_str(&op.plan("outbound_watch")).unwrap();
        assert_eq!(plan["configured"], true);
        assert_eq!(plan["eth_finality"], json!({"below_latest": 0}));
        assert_eq!(plan["calls"][0]["method"], "init_defaults");
        assert!(plan["calls"].as_array().unwrap().len() > 10);
        assert!(deps.calls().is_empty(), "plan calls nothing");
        let st: Value = serde_json::from_str(&op.status()).unwrap();
        assert_eq!(st["jobs"]["outbound_watch"]["interval_s"], 900);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_watch_run_once_is_detached_and_an_unreachable_node_pages() {
        let dir = temp_dir("watch_unreach");
        let (op, deps, events) = watch_op(NodeMode::Unreachable, &dir);
        op.configure(WATCH_CFG);
        let t = Instant::now();
        let v: Value = serde_json::from_str(&op.run_once("outbound_watch")).unwrap();
        assert_eq!((v["ok"].clone(), v["started"].clone()), (json!(true), json!(true)), "{v}");
        assert!(t.elapsed() < Duration::from_millis(200), "run_once returns at once");
        assert!(wait_until(Duration::from_secs(10), || not_busy(&op)));
        let calls = deps.calls();
        assert_eq!(calls[0], "init_defaults", "{calls:?}");
        assert_eq!(calls.iter().filter(|c| *c == "init_defaults").count(), 1);
        let st = op.status_snapshot().jobs["outbound_watch"].clone();
        let w = st.watch.clone().unwrap();
        assert_eq!(w["level"], "page", "{w}");
        assert_eq!(w["check_exit"], 2);
        assert!(w["line"].as_str().unwrap().contains("Connection refused"), "{w}");
        assert_eq!(st.last_error.unwrap().code, "check_error");
        let alarms = events.alarms.lock().unwrap().clone();
        assert_eq!(alarms.len(), 1, "{alarms:?}");
        assert_eq!((alarms[0].0.as_str(), alarms[0].1.as_str()), ("outbound_watch", "page"));
        assert_eq!(events.steps_done.lock().unwrap().len(), 1);
        // the files: under outbound_watch/, the run folder by digest
        let wd = dir.join(WATCH_DIR);
        assert_eq!(fs::read_to_string(wd.join("alarm")).unwrap(), "page\n");
        assert!(wd.join("state.json").exists() && wd.join("last.txt").exists() && wd.join("watch.log").exists());
        assert_eq!(fs::read_dir(wd.join("runs").join("d1d1d1d1d1d1d1d1")).unwrap().count(), 1);
        // the level is kept across a restart: a new operator on the folder shows it
        let (op2, _, _) = watch_op(NodeMode::Unreachable, &dir);
        assert_eq!(op2.status_snapshot().jobs["outbound_watch"].watch.as_ref().unwrap()["level"], "page");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_watch_alarms_on_a_page_and_on_a_change_only() {
        let dir = temp_dir("watch_levels");
        let (op, deps, events) = watch_op(NodeMode::Unreachable, &dir);
        op.configure(WATCH_CFG);
        let tick = |idle: bool| {
            deps.idle.store(idle, Ordering::SeqCst);
            let v: Value = serde_json::from_str(&op.run_once("outbound_watch")).unwrap();
            assert_eq!(v["ok"], true, "{v}");
            assert!(wait_until(Duration::from_secs(10), || not_busy(&op)));
        };
        for idle in [false, false, true, true, false] {
            tick(idle);
        }
        let levels: Vec<String> = events.alarms.lock().unwrap().iter().map(|a| a.1.clone()).collect();
        assert_eq!(levels, ["page", "page", "ok", "page"]);
        assert_eq!(events.steps_done.lock().unwrap().len(), 5);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_watch_one_tick_at_a_time_and_a_stop_ends_a_get_in_flight() {
        let dir = temp_dir("watch_hang");
        let (op, deps, events) = watch_op(NodeMode::Hang, &dir);
        op.configure(WATCH_CFG);
        let v: Value = serde_json::from_str(&op.run_once("outbound_watch")).unwrap();
        assert_eq!(v["started"], true);
        assert!(wait_until(Duration::from_secs(10), || deps.node_gets.load(Ordering::SeqCst) >= 1));
        let v: Value = serde_json::from_str(&op.run_once("outbound_watch")).unwrap();
        assert_eq!(v["error"]["code"], "busy", "{v}");
        let t = Instant::now();
        assert!(op.shutdown(), "unload ends the tick in flight");
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert!(not_busy(&op));
        // a stopped tick records nothing
        assert!(op.status_snapshot().jobs["outbound_watch"].watch.is_none());
        assert!(events.steps_done.lock().unwrap().is_empty() && events.alarms.lock().unwrap().is_empty());
        assert!(!dir.join(WATCH_DIR).join("status.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_watch_stop_during_a_long_node_walk_returns_within_a_second() {
        let dir = temp_dir("watch_walk");
        let (op, deps, events) = watch_op(NodeMode::Pages, &dir);
        op.set_watch_pacing(Duration::ZERO, crate::outbound::node::GET_GAP); // the real pacing: one GET a second
        op.configure(WATCH_CFG);
        assert_eq!(serde_json::from_str::<Value>(&op.start("outbound_watch")).unwrap()["ok"], true);
        assert!(wait_until(Duration::from_secs(10), || deps.node_gets.load(Ordering::SeqCst) >= 3));
        let t = Instant::now();
        op.stop("outbound_watch");
        assert!(wait_until(Duration::from_secs(1), || op.status_snapshot().jobs["outbound_watch"].state == JobState::Stopped));
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        let gets = deps.node_gets.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(1_200));
        assert_eq!(deps.node_gets.load(Ordering::SeqCst), gets, "no GET after the stop");
        assert!(events.alarms.lock().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- outbound_prep in the runtime ----

    /// The gate of the Python updater tests' fakes (from testdata/outbound_prep/agreement.json), and a node that
    /// refuses connections or hangs until the stop flag is set.
    struct PrepDeps {
        answers: Value,
        vault: String,
        gate_down: AtomicBool,
        hang: AtomicBool,
        calls: Mutex<Vec<String>>,
        node_gets: AtomicUsize,
    }

    impl PrepDeps {
        fn new() -> Self {
            let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/outbound_prep/agreement.json");
            let a: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            Self {
                answers: a["gates"]["answers"]["default"].clone(),
                vault: a["gates"]["vault"].as_str().unwrap().to_string(),
                gate_down: AtomicBool::new(false),
                hang: AtomicBool::new(false),
                calls: Mutex::new(Vec::new()),
                node_gets: AtomicUsize::new(0),
            }
        }
    }

    impl Deps for PrepDeps {
        fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
            Ok("0x1".into())
        }

        fn lez_height(&self) -> Result<i64, String> {
            Ok(1)
        }

        fn eth_init_defaults(&self) -> Result<String, String> {
            Ok(r#"{"ok":true,"applied":false,"seeded":{}}"#.into())
        }

        fn eth_raw_rpc(&self, _chain_id: i64, method: &str, params_json: &str, _t: Duration) -> Result<String, String> {
            self.calls.lock().unwrap().push(method.to_string());
            if self.gate_down.load(Ordering::SeqCst) {
                return Ok(r#"{"ok":false,"code":"rpc_error","error":"execution reverted"}"#.into());
            }
            let p: Value = serde_json::from_str(params_json).unwrap();
            let r = match method {
                "eth_blockNumber" => json!("0x895440"),
                "eth_call" => {
                    let to = p[0]["to"].as_str().unwrap();
                    let who = if to.eq_ignore_ascii_case(&self.vault) { "vault" } else { "gate" };
                    self.answers[format!("{who}|{}", &p[0]["data"].as_str().unwrap()[2..10])].clone()
                }
                other => panic!("method {other}"),
            };
            Ok(json!({"ok": true, "result": r}).to_string())
        }

        fn node_get(&self, url: &str, _path: &str, stop: &AtomicBool) -> Result<Value, String> {
            assert_eq!(url, "http://127.0.0.1:18080");
            self.node_gets.fetch_add(1, Ordering::SeqCst);
            if self.hang.load(Ordering::SeqCst) {
                let t = Instant::now();
                while !stop.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(30) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                return Err("stopped".into());
            }
            Err("connect 127.0.0.1:18080: Connection refused (os error 61)".into())
        }
    }

    /// A config for the folder `dir`: two private executables that must never run in these tests (a tick pages or is
    /// stopped before the executor's steps), the genesis state file, the checkpoint post's slot.
    fn prep_cfg(dir: &Path, extra: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for n in ["outbound_host", "l1sig"] {
            let p = bin.join(n);
            fs::write(&p, format!("#!/bin/sh\ntouch {}/RAN-{n}\nexit 1\n", dir.display())).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(dir.join("state0.bin"), "genesis state").unwrap();
        format!(
            r#"{{"chain_id": 11155111, "jobs": {{"outbound_prep": {{"interval_s": 900{extra},
            "gate": "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a", "node_url": "http://127.0.0.1:18080",
            "lez_rpc": "http://127.0.0.1:3601", "outbound_host": "{b}/outbound_host", "l1sig": "{b}/l1sig",
            "genesis": {{"tip": 24739, "state": "{d}/state0.bin"}},
            "start_msg": {{"msg": "0x52cf37829874b9a2d802277c9d9884390e6487b72c66622ad71218089e0601fc", "slot": 6258600}},
            "eth_finality": {{"below_latest": 0}}}}}}}}"#,
            b = bin.display(),
            d = dir.display()
        )
    }

    fn prep_op(dir: &Path) -> (Operator, Arc<PrepDeps>, Arc<RecordingEvents>) {
        let deps = Arc::new(PrepDeps::new());
        let events = Arc::new(RecordingEvents::default());
        let logger = Logger::with_options(None, 5 * 1024 * 1024, false);
        let op = Operator::with_logger(deps.clone(), Arc::new(SystemClock), events.clone(), Some(dir.to_path_buf()), logger);
        op.set_watch_pacing(Duration::ZERO, Duration::from_millis(20));
        (op, deps, events)
    }

    fn prep_idle(op: &Operator) -> bool {
        op.inner.state.lock().unwrap().jobs["outbound_prep"].oneshot_stop.is_none()
    }

    #[test]
    fn outbound_prep_refuses_to_run_unconfigured_and_plans_without_calls() {
        let dir = temp_dir("prep_unconf");
        let (op, deps, _) = prep_op(&dir);
        for r in [op.start("outbound_prep"), op.run_once("outbound_prep")] {
            let v: Value = serde_json::from_str(&r).unwrap();
            assert_eq!(v["error"]["code"], "not_configured", "{v}");
        }
        let plan: Value = serde_json::from_str(&op.plan("outbound_prep")).unwrap();
        assert_eq!((plan["ok"].clone(), plan["configured"].clone()), (json!(true), json!(false)));
        let v: Value = serde_json::from_str(&op.configure(&prep_cfg(&dir, ""))).unwrap();
        assert_eq!(v["ok"], true, "{v}");
        let plan: Value = serde_json::from_str(&op.plan("outbound_prep")).unwrap();
        assert_eq!(plan["configured"], true, "{plan}");
        assert_eq!(plan["calls"][0]["method"], "init_defaults");
        assert!(plan["calls"].as_array().unwrap().len() > 15, "{plan}");
        assert_eq!(plan["ready"], json!([]));
        assert!(plan["calls"].to_string().contains("--failsafe --no-exec"));
        assert!(deps.calls.lock().unwrap().is_empty(), "plan calls nothing");
        let st: Value = serde_json::from_str(&op.status()).unwrap();
        assert_eq!(st["jobs"]["outbound_prep"]["interval_s"], 900);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_prep_run_once_is_detached_and_an_unreachable_node_pages_before_any_step() {
        let dir = temp_dir("prep_unreach");
        let (op, deps, events) = prep_op(&dir);
        op.configure(&prep_cfg(&dir, ""));
        let t = Instant::now();
        let v: Value = serde_json::from_str(&op.run_once("outbound_prep")).unwrap();
        assert_eq!((v["ok"].clone(), v["started"].clone()), (json!(true), json!(true)), "{v}");
        assert!(t.elapsed() < Duration::from_millis(200), "run_once returns at once");
        assert!(wait_until(Duration::from_secs(10), || prep_idle(&op)));
        let st = op.status_snapshot().jobs["outbound_prep"].clone();
        let p = st.prep.clone().unwrap();
        assert_eq!(p["level"], "page", "{p}");
        let line = p["line"].as_str().unwrap();
        assert!(line.starts_with("l1sig-update-prep failed (exit 2): ERROR: "), "{line}");
        assert!(line.contains("Connection refused"), "{line}");
        assert_eq!(st.last_error.unwrap().code, "prep_page");
        assert!(deps.node_gets.load(Ordering::SeqCst) >= 1);
        let alarms = events.alarms.lock().unwrap().clone();
        assert_eq!(alarms.len(), 1, "{alarms:?}");
        assert_eq!((alarms[0].0.as_str(), alarms[0].1.as_str()), ("outbound_prep", "page"));
        assert_eq!(events.steps_done.lock().unwrap().len(), 1);
        let pd = dir.join(PREP_DIR);
        assert_eq!(fs::read_to_string(pd.join("alarm")).unwrap(), "page\n");
        assert_eq!(fs::read_to_string(pd.join("states/24739.bin")).unwrap(), "genesis state");
        assert!(pd.join("updater.log").exists() && pd.join("state.json").exists());
        for n in ["outbound_host", "l1sig"] {
            assert!(!dir.join(format!("RAN-{n}")).exists(), "{n} ran");
        }
        // the level is kept across a restart
        let (op2, _, _) = prep_op(&dir);
        assert_eq!(op2.status_snapshot().jobs["outbound_prep"].prep.as_ref().unwrap()["level"], "page");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_prep_pages_once_when_the_gate_cannot_be_read() {
        let dir = temp_dir("prep_gate");
        let (op, deps, events) = prep_op(&dir);
        deps.gate_down.store(true, Ordering::SeqCst);
        op.configure(&prep_cfg(&dir, ""));
        for _ in 0..2 {
            assert_eq!(serde_json::from_str::<Value>(&op.run_once("outbound_prep")).unwrap()["ok"], true);
            assert!(wait_until(Duration::from_secs(10), || prep_idle(&op)));
        }
        let st = op.status_snapshot().jobs["outbound_prep"].clone();
        let line = st.prep.unwrap()["line"].as_str().unwrap().to_string();
        assert!(line.starts_with("ERROR reading the gate: RpcError: eth_blockNumber"), "{line}");
        assert!(line.contains("execution reverted"), "{line}");
        assert_eq!(st.last_error.unwrap().code, "gate_read_error");
        assert_eq!(events.alarms.lock().unwrap().len(), 2, "a page alarms on every tick");
        assert_eq!(deps.node_gets.load(Ordering::SeqCst), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_prep_one_tick_at_a_time_and_a_stop_ends_it_recording_nothing() {
        let dir = temp_dir("prep_hang");
        let (op, deps, events) = prep_op(&dir);
        deps.hang.store(true, Ordering::SeqCst);
        op.configure(&prep_cfg(&dir, ""));
        assert_eq!(serde_json::from_str::<Value>(&op.run_once("outbound_prep")).unwrap()["started"], true);
        assert!(wait_until(Duration::from_secs(10), || deps.node_gets.load(Ordering::SeqCst) >= 1));
        let v: Value = serde_json::from_str(&op.run_once("outbound_prep")).unwrap();
        assert_eq!(v["error"]["code"], "busy", "{v}");
        let t = Instant::now();
        assert!(op.shutdown(), "unload ends the tick in flight");
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert!(prep_idle(&op));
        assert!(op.status_snapshot().jobs["outbound_prep"].prep.is_none());
        assert!(events.steps_done.lock().unwrap().is_empty() && events.alarms.lock().unwrap().is_empty());
        let pd = dir.join(PREP_DIR);
        assert!(!pd.join("status.json").exists() && !pd.join("alarm").exists());
        assert_eq!(fs::read_dir(pd.join("prep")).map(|d| d.count()).unwrap_or(0), 0, "the stopped tick's folder was kept");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn outbound_prep_autostarts_from_a_stored_config() {
        let dir = temp_dir("prep_auto");
        {
            let (op, _, _) = prep_op(&dir);
            let v: Value = serde_json::from_str(&op.configure(&prep_cfg(&dir, r#", "autostart": true"#))).unwrap();
            assert_eq!(v["ok"], true, "{v}");
            assert!(op.shutdown());
        }
        let (op, _, events) = prep_op(&dir);
        assert!(wait_until(Duration::from_secs(5), || op.status_snapshot().jobs["outbound_prep"].state == JobState::Running));
        assert!(events.job_states.lock().unwrap().iter().any(|(j, s)| j == "outbound_prep" && s == "running"));
        assert!(op.shutdown());
        let _ = fs::remove_dir_all(&dir);
    }

    // --- claim_relay ---

    use crate::relay::chain::LezCore;
    use crate::relay::service_tests as rs;

    struct RelayDeps {
        lez: Arc<rs::SeqLez>,
        opened_with: Mutex<Vec<String>>,
        lez_down: AtomicBool,
    }

    impl Deps for RelayDeps {
        fn eth_block(&self, _chain_id: i64) -> Result<String, String> {
            Err("no eth here".into())
        }
        fn lez_height(&self) -> Result<i64, String> {
            if self.lez_down.load(Ordering::SeqCst) {
                return Err("lez_core is not loaded: run `logosctl module load lez_core` first".into());
            }
            self.lez.height()
        }
        fn lez_open(&self, c: &str, st: &str, p: &str) -> Result<i64, String> {
            self.opened_with.lock().unwrap().push(p.to_owned());
            self.lez.open(c, st, p)
        }
        fn lez_account(&self, id: &str) -> Result<String, String> {
            self.lez.account(id)
        }
        fn lez_balance(&self, id: &str) -> Result<String, String> {
            self.lez.balance(id)
        }
        fn lez_sequencer_addr(&self) -> Result<String, String> {
            self.lez.sequencer_addr()
        }
    }

    struct RelayRig {
        dir: PathBuf,
        port: u16,
        op: Operator,
        deps: Arc<RelayDeps>,
        events: Arc<RecordingEvents>,
        stop_seq: Arc<AtomicBool>,
        config: String,
    }

    impl Drop for RelayRig {
        fn drop(&mut self) {
            self.stop_seq.store(true, Ordering::SeqCst);
            let _ = self.op.shutdown();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn relay_rig(label: &str) -> RelayRig {
        let dir = temp_dir(label);
        let stop_seq = Arc::new(AtomicBool::new(false));
        let rpc = rs::sequencer(Arc::clone(&stop_seq));
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let j = rs::job(&dir, &rpc, &format!("127.0.0.1:{port}"));
        let pw = dir.join("pw");
        rs::file_600(&pw, "s3cret-pw\n");
        let config = json!({"chain_id": 1, "password_file": pw, "jobs": {"claim_relay": {"interval_s": 3, "relay": {
            "listen": j.listen, "sequencer": rpc, "cli": j.cli, "wallet_config": j.wallet_config, "wallet_storage": j.wallet_storage,
            "bridge": j.settings.bridge, "token_program": j.token_program, "payer": format!("Public/{}", j.settings.payer),
            "min_payer_balance": 1000, "bind_payer": true}}}})
        .to_string();
        let deps = Arc::new(RelayDeps { lez: rs::lez_with_payer(&rpc, 0), opened_with: Mutex::new(vec![]), lez_down: AtomicBool::new(false) });
        let events = Arc::new(RecordingEvents::default());
        let op = Operator::new(deps.clone(), Arc::new(SystemClock), events.clone(), Some(dir.join("persist")));
        RelayRig { dir, port, op, deps, events, stop_seq, config }
    }

    fn relay_status(op: &Operator) -> Value {
        serde_json::from_str::<Value>(&op.status()).unwrap()["jobs"]["claim_relay"].clone()
    }

    fn http(port: u16, raw: &str) -> Value {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap_or("null")).unwrap_or(Value::Null)
    }

    fn post_relay(port: u16, body: &str) -> Value {
        http(port, &format!("POST /relay HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()))
    }

    #[test]
    fn claim_relay_refuses_to_run_unconfigured_and_plans_without_calls() {
        let rig = relay_rig("relay_unconf");
        for answer in [rig.op.start("claim_relay"), rig.op.run_once("claim_relay")] {
            let v: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(v["error"]["code"], "not_configured", "{v}");
        }
        let plan: Value = serde_json::from_str(&rig.op.plan("claim_relay")).unwrap();
        assert_eq!((plan["ok"].clone(), plan["configured"].clone()), (json!(true), json!(false)));
        assert_eq!(serde_json::from_str::<Value>(&rig.op.configure(&rig.config)).unwrap()["ok"], true);
        let plan: Value = serde_json::from_str(&rig.op.plan("claim_relay")).unwrap();
        assert_eq!(plan["configured"], true);
        let methods: Vec<&str> = plan["calls"].as_array().unwrap().iter().filter_map(|c| c["method"].as_str()).collect();
        assert_eq!(methods, ["get_current_block_height", "open", "get_sequencer_addr", "get_account_public", "get_balance"]);
        assert_eq!(plan["payer"], json!(rs::PAYER), "Public/ taken off");
        assert!(!plan.to_string().contains("s3cret"));
        assert!(rig.deps.lez.0.calls.lock().unwrap().is_empty() && rig.deps.opened_with.lock().unwrap().is_empty(), "plan calls nothing");
        assert!(relay_status(&rig.op)["relay"].is_null());
    }

    #[test]
    fn claim_relay_serves_while_running_and_a_stop_frees_its_port() {
        let rig = relay_rig("relay_run");
        assert_eq!(serde_json::from_str::<Value>(&rig.op.configure(&rig.config)).unwrap()["ok"], true);
        assert_eq!(serde_json::from_str::<Value>(&rig.op.start("claim_relay")).unwrap()["ok"], true);
        let listening = || relay_status(&rig.op)["relay"]["listening"].is_string();
        assert!(wait_until(Duration::from_secs(10), listening), "{}", relay_status(&rig.op));
        // the password reached lez_core.open (its line break dropped), and nowhere else
        assert_eq!(*rig.deps.opened_with.lock().unwrap(), vec!["s3cret-pw".to_string()]);
        let tx = format!("ab{}cd", "5ec2e7".repeat(20));
        assert_eq!(post_relay(rig.port, &json!({"tx": tx, "check_only": true}).to_string()), json!({"ok": true, "checked": true}));
        let sent = post_relay(rig.port, &json!({"tx": tx}).to_string());
        assert_eq!(sent["ok"], true, "{sent}");
        let info = http(rig.port, "GET /relay/info HTTP/1.1\r\n\r\n");
        assert_eq!((info["payer"].clone(), info["payer_next_key"].clone()), (json!(rs::PAYER), json!("02ab")));
        // a stop: stopped, and the port free again within a second
        rig.op.stop("claim_relay");
        assert!(wait_until(Duration::from_secs(5), || relay_status(&rig.op)["state"] == "stopped"));
        assert!(relay_status(&rig.op)["relay"]["listening"].is_null(), "a stopped relay listens nowhere");
        let t = Instant::now();
        let freed = wait_until(Duration::from_secs(1), || std::net::TcpListener::bind(("127.0.0.1", rig.port)).is_ok());
        assert!(freed, "the port is free {:?} after the stop", t.elapsed());
        // started again in the same daemon: it binds again and knows the claim in flight
        assert_eq!(serde_json::from_str::<Value>(&rig.op.start("claim_relay")).unwrap()["ok"], true);
        assert!(wait_until(Duration::from_secs(10), || {
            relay_status(&rig.op)["relay"]["listening"].is_string() && std::net::TcpStream::connect(("127.0.0.1", rig.port)).is_ok()
        }));
        let busy = post_relay(rig.port, &json!({"tx": tx}).to_string());
        assert!(busy["reason"].as_str().unwrap_or("").starts_with("stale nonce: busy"), "{busy}");
        assert_eq!(rig.deps.opened_with.lock().unwrap().len(), 1, "the wallet stays open: not opened again");
        rig.op.stop("claim_relay");
        assert!(wait_until(Duration::from_secs(5), || relay_status(&rig.op)["state"] == "stopped"));
        // no secret and no transaction bytes in status, logs, config, events or the relay's files
        let persist = rig.dir.join("persist");
        let mut texts = vec![rig.op.status(), format!("{:?}", rig.events.steps_done.lock().unwrap()), format!("{:?}", rig.events.alarms.lock().unwrap())];
        for f in [STATUS_FILE_NAME, LOG_FILE_NAME, CONFIG_FILE_NAME] {
            texts.push(fs::read_to_string(persist.join(f)).unwrap_or_default());
        }
        for e in fs::read_dir(persist.join(RELAY_DIR)).unwrap().flatten() {
            if e.file_type().unwrap().is_file() {
                texts.push(fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
        for t in &texts {
            assert!(!t.contains("s3cret") && !t.contains("5ec2e7"), "{t}");
        }
        assert!(rig.events.alarms.lock().unwrap().is_empty(), "{:?}", rig.events.alarms.lock().unwrap());
    }

    #[test]
    fn claim_relay_a_failed_start_says_which_call_and_alarms_once() {
        let rig = relay_rig("relay_fail");
        assert_eq!(serde_json::from_str::<Value>(&rig.op.configure(&rig.config)).unwrap()["ok"], true);
        rig.deps.lez_down.store(true, Ordering::SeqCst);
        let idle = || !rig.op.inner.state.lock().unwrap().jobs["claim_relay"].busy;
        for _ in 0..2 {
            let v: Value = serde_json::from_str(&rig.op.run_once("claim_relay")).unwrap();
            assert_eq!(v["started"], true, "{v}");
            assert!(wait_until(Duration::from_secs(5), idle));
        }
        let st = relay_status(&rig.op);
        assert_eq!(st["last_error"]["code"], "relay_start_failed", "{st}");
        assert!(st["last_error"]["message"].as_str().unwrap().contains("logosctl module load lez_core"), "{st}");
        assert_eq!(st["relay"]["checks"][0], json!({"call": "lez_core.get_current_block_height", "ok": false,
            "error": "lez_core is not loaded: run `logosctl module load lez_core` first"}));
        assert_eq!(rig.events.alarms.lock().unwrap().len(), 1, "the same error is alarmed once");
        // lez_core back: a run_once opens the relay without a listener, makes a pass, and binds the payer
        rig.deps.lez_down.store(false, Ordering::SeqCst);
        let _ = rig.op.run_once("claim_relay");
        assert!(wait_until(Duration::from_secs(5), idle));
        let st = relay_status(&rig.op);
        assert!(st["last_error"].is_null() && st["relay"]["listening"].is_null(), "{st}");
        assert_eq!(st["relay"]["payer_account"], json!({"nonce": 0, "balance": "100000000"}));
        assert!(rig.dir.join("wallet").join("relay-chain.json").exists());
        assert!(std::net::TcpListener::bind(("127.0.0.1", rig.port)).is_ok(), "run_once opens no listener");
    }
}
