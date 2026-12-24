//! The running relay: its folder (`<persistence>/claim_relay/`), the wallet opened in `lez_core`, the start-up
//! checks (each `lez_core` call by name in `status`), the payer binding, the listener, and one reconcile pass a tick.
//! The relay's own lock (`relay`) is held across a request's CLI child and chain reads, one request at a time as
//! `relayer.py`'s `LOCK`; no module method takes it (`status` reads the snapshot each pass and request leaves).

use super::chain::{LezChain, LezCore};
use super::cli::{self, ProcessCosign};
use super::core::{self, Binding, Ctx, KeySource, Relay, RelayLog, Settings, State, Status, Store};
use super::crypto::{b58_decode32, random_hex32};
use super::serve::{self, Decide};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const STATE_FILE: &str = "state.json";
pub const LOG_FILE: &str = "relay.log";
pub const STATUS_FILE: &str = "status.json";
pub const BINDING_NAME: &str = "relay-chain.json";
pub const CLI_HOME: &str = "cli-home";

/// What the relay's log lines also go to (the module's log and alarms).
pub type OnEvent = Box<dyn Fn(&str, &Value) + Send + Sync>;

/// claim_relay's settings, resolved from the config.
#[derive(Clone, Debug, PartialEq)]
pub struct RelayJob {
    pub listen: String,
    pub sequencer: String,
    pub cli: PathBuf,
    pub wallet_config: PathBuf,
    pub wallet_storage: PathBuf,
    pub network: Option<PathBuf>,
    pub auth_file: Option<PathBuf>,
    pub desk_state: Option<PathBuf>,
    pub token_program: String,
    pub settings: Settings,
    pub queue: usize,
    pub cli_timeout: Duration,
    pub bind_payer: bool,
}

impl RelayJob {
    /// Where the payer's chain binding lives: beside the wallet storage, so it stays with the key.
    pub fn binding_path(&self) -> PathBuf {
        self.wallet_storage.parent().unwrap_or(Path::new("/")).join(BINDING_NAME)
    }
}

/// `status.json`-style writes: a temporary file, fsync, rename; mode 600.
pub fn write_600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

struct FileStore(PathBuf);

impl Store for FileStore {
    fn save(&self, s: &State) -> Result<(), String> {
        let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
        write_600(&self.0, text.as_bytes())
    }
}

/// `relay.log` (one JSON line a decision, mode 600) and the module's own log and alarms.
pub struct FileLog {
    path: PathBuf,
    last: Mutex<Value>,
    on_event: OnEvent,
}

impl RelayLog for FileLog {
    fn log(&self, event: &str, fields: Value) {
        let mut line = match fields {
            Value::Object(m) => Value::Object(m),
            other => json!({"detail": other}),
        };
        line["event"] = json!(event);
        line["at"] = json!(crate::status::format_rfc3339_ms(now_s() * 1000));
        let mut o = std::fs::OpenOptions::new();
        o.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        if let Ok(mut f) = o.open(&self.path) {
            let _ = writeln!(f, "{line}");
        }
        (self.on_event)(event, &line);
        *self.last.lock().unwrap() = line;
    }
}

struct UrandomKeys;

impl KeySource for UrandomKeys {
    fn new_key(&self) -> Result<String, String> {
        random_hex32()
    }
}

fn now_s() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The filter's shared secret: the file checked like a password file, at least 32 characters.
pub fn load_auth(path: &Path) -> Result<String, String> {
    let v = cli::read_password(path).map_err(|e| e.replace("password_file", "auth_file"))?;
    let v = v.trim().to_owned();
    if v.len() < 32 {
        return Err("the relay's shared secret (auth_file) must be at least 32 characters".into());
    }
    Ok(v)
}

/// `cli-home/wallet_config.json` and `cli-home/storage.json` as links to the configured files.
fn make_home(home: &Path, config: &Path, storage: &Path) -> Result<(), String> {
    std::fs::create_dir_all(home).map_err(|e| format!("{}: {e}", home.display()))?;
    for (name, target) in [("wallet_config.json", config), ("storage.json", storage)] {
        let link = home.join(name);
        match std::fs::symlink_metadata(&link) {
            Ok(m) if m.file_type().is_symlink() => {
                if std::fs::read_link(&link).ok().as_deref() == Some(target) {
                    continue;
                }
                std::fs::remove_file(&link).map_err(|e| format!("{}: {e}", link.display()))?;
            }
            Ok(_) => return Err(format!("{} is not a link of ours: move it away", link.display())),
            Err(_) => {}
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &link).map_err(|e| format!("{}: {e}", link.display()))?;
    }
    Ok(())
}

fn norm_url(u: &str) -> String {
    u.trim().trim_end_matches('/').to_ascii_lowercase()
}

pub struct Service {
    pub job: RelayJob,
    dir: PathBuf,
    home: PathBuf,
    password_file: Option<PathBuf>,
    lez: Arc<dyn LezCore>,
    stop: Arc<AtomicBool>,
    relay: Mutex<Relay>,
    log: FileLog,
    info_cache: Mutex<Option<(u64, BTreeMap<String, String>)>>,
    snapshot: Mutex<Value>,
    checks: Vec<Value>,
    listening: Mutex<Option<String>>,
}

fn check(checks: &mut Vec<Value>, call: &str, r: Result<String, String>) -> Result<String, String> {
    checks.push(match &r {
        Ok(v) => json!({"call": call, "ok": true, "result": v}),
        Err(e) => json!({"call": call, "ok": false, "error": e}),
    });
    r.map_err(|e| format!("{call}: {e}"))
}

impl Service {
    fn chain(&self) -> LezChain<'_> {
        LezChain {
            lez: &*self.lez,
            rpc: &self.job.sequencer,
            payer: &self.job.settings.payer,
            bridge: b58_decode32(&self.job.settings.bridge).unwrap_or([0; 32]),
            stop: &self.stop,
        }
    }

    fn cosign(&self) -> ProcessCosign<'_> {
        ProcessCosign {
            cli: &self.job.cli,
            home: &self.home,
            password_file: self.password_file.as_deref(),
            sequencer: &self.job.sequencer,
            network: self.job.network.as_deref(),
            dir: &self.dir,
            bridge: &self.job.settings.bridge,
            token_program: &self.job.token_program,
            payer: &self.job.settings.payer,
            max_gas: self.job.settings.max_gas,
            max_fee: self.job.settings.max_fee,
            timeout: self.job.cli_timeout,
            stop: &self.stop,
        }
    }

    /// Opens the relay: the folder, the wallet in `lez_core`, the checks, the binding, the state; and the listener
    /// when `listen` (a `run_once` pass without a running loop opens no listener).
    pub fn open(
        job: RelayJob,
        dir: PathBuf,
        password_file: Option<PathBuf>,
        lez: Arc<dyn LezCore>,
        stop: Arc<AtomicBool>,
        on_event: OnEvent,
        listen: bool,
    ) -> Result<Arc<Service>, (String, Vec<Value>)> {
        let mut checks = Vec::new();
        let r = Self::prepare(&job, &dir, password_file.as_deref(), &*lez, &stop, &mut checks);
        if let Err(e) = r {
            return Err((e, checks));
        }
        let home = dir.join(CLI_HOME);
        let log = FileLog { path: dir.join(LOG_FILE), last: Mutex::new(Value::Null), on_event };
        let state: State = match std::fs::read_to_string(dir.join(STATE_FILE)) {
            Ok(t) => match serde_json::from_str(&t) {
                Ok(s) => s,
                Err(e) => return Err((format!("{}: not the relay's state ({e}); nothing changed", dir.join(STATE_FILE).display()), checks)),
            },
            Err(_) => State::default(),
        };
        let mut relay = Relay::new(state);
        relay.recover(&log);
        relay.prune(now_s());
        if let Err(e) = (FileStore(dir.join(STATE_FILE))).save(&relay.state) {
            return Err((e, checks));
        }
        let swept = cli::sweep(&dir);
        let svc = Service {
            job,
            dir,
            home,
            password_file,
            lez,
            stop,
            relay: Mutex::new(relay),
            log,
            info_cache: Mutex::new(None),
            snapshot: Mutex::new(Value::Null),
            checks,
            listening: Mutex::new(None),
        };
        let auth = match &svc.job.auth_file {
            Some(p) => match load_auth(p) {
                Ok(a) => Some(a),
                Err(e) => return Err((e, svc.checks)),
            },
            None => None,
        };
        svc.log.log(
            "start",
            json!({"listen": if listen { json!(svc.job.listen) } else { Value::Null }, "payer": svc.job.settings.payer,
                   "bridge": svc.job.settings.bridge, "token_program": svc.job.token_program, "max_gas": svc.job.settings.max_gas,
                   "max_fee": svc.job.settings.max_fee, "daily_max": svc.job.settings.daily_max, "ip_daily_max": svc.job.settings.ip_daily_max,
                   "burn_daily_max": svc.job.settings.burn_daily_max, "ip_daily_burns": svc.job.settings.ip_daily_burns,
                   "floor": svc.job.settings.min_payer_balance.to_string(), "desk_only": svc.job.settings.desk_only,
                   "dry_run": svc.job.settings.dry_run, "proxy_auth": auth.is_some(), "queue": svc.job.queue, "swept": swept}),
        );
        if !listen {
            return Ok(Arc::new(svc));
        }
        let svc = Arc::new(svc);
        let decide: Arc<dyn Decide> = Arc::new(Front(Arc::clone(&svc)));
        let server =
            serve::start(&svc.job.listen, decide, auth, svc.job.queue, Arc::clone(&svc.stop)).map_err(|e| (e, svc.checks.clone()))?;
        *svc.listening.lock().unwrap() = Some(server.addr.to_string());
        Ok(svc)
    }

    fn prepare(job: &RelayJob, dir: &Path, pw: Option<&Path>, lez: &dyn LezCore, stop: &AtomicBool, checks: &mut Vec<Value>) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        crate::outbound::prep::check_binary(&job.cli).map_err(|e| format!("cli {} {e}", job.cli.display()))?;
        make_home(&dir.join(CLI_HOME), &job.wallet_config, &job.wallet_storage)?;
        // the wallet in lez_core: opened unless one is open already
        let h = lez.height();
        check(checks, "lez_core.get_current_block_height", h.clone().map(|h| h.to_string()))?;
        if h.unwrap_or(0) <= 0 {
            let password = match pw {
                Some(p) => cli::read_password(p)?,
                None => String::new(),
            };
            let cfg = job.wallet_config.to_string_lossy();
            let st = job.wallet_storage.to_string_lossy();
            let r = lez.open(&cfg, &st, &password).map_err(|e| cli::without(&e, &password));
            drop(password);
            let r = match r {
                Ok(0) => Ok("0 (opened)".to_owned()),
                Err(e) if e.contains("already open") => Ok(format!("already open ({e})")),
                Ok(n) => Err(format!(
                    "answered {n}: the wallet did not open (its storage path or password, or another wallet is open and its \
                     sequencer does not answer); lez_core's line in the daemon log says which"
                )),
                Err(e) => Err(e),
            };
            check(checks, "lez_core.open", r)?;
            let h = lez.height();
            check(checks, "lez_core.get_current_block_height", h.clone().map(|h| h.to_string()))?;
            if h.unwrap_or(0) <= 0 {
                return Err("lez_core opened the wallet but answers block height 0: the sequencer is not reachable".into());
            }
        }
        let addr = check(checks, "lez_core.get_sequencer_addr", lez.sequencer_addr())?;
        if norm_url(&addr) != norm_url(&job.sequencer) {
            return Err(format!(
                "lez_core reads from {addr:?} (the open wallet's sequencer), the relay's sequencer is {:?}: they must be the same",
                job.sequencer
            ));
        }
        let bridge = b58_decode32(&job.settings.bridge)?;
        let chain = LezChain { lez, rpc: &job.sequencer, payer: &job.settings.payer, bridge, stop };
        let payer = chain.payer_account();
        let payer = check(checks, "lez_core.get_account_public (payer)", payer.map(|a| format!("nonce {}", a.nonce)))?;
        let balance = chain.payer_balance();
        check(
            checks,
            "lez_core.get_balance (payer)",
            balance.map(|b| b.to_string()).ok_or_else(|| "no answer (no wallet open, or the sequencer is unreachable)".to_owned()),
        )?;
        // the binding (review M2)
        let (channel, genesis) = chain.identity().map_err(|e| format!("the chain's identity over JSON-RPC: {e}"))?;
        let path = job.binding_path();
        let read = |p: &Path| -> Result<Option<Binding>, String> {
            match std::fs::read_to_string(p) {
                Ok(t) => serde_json::from_str(&t).map(Some).map_err(|e| format!("{}: {e}", p.display())),
                Err(_) => Ok(None),
            }
        };
        let mut b = read(&path)?;
        if b.is_none() && job.bind_payer {
            let n = core::RelayChain::nonce(&chain, &job.settings.payer)?;
            if n != 0 {
                return Err(format!(
                    "the payer's nonce on this chain is {n}: it has signed here already; bind only a new key ({payer})"
                ));
            }
            let nb = Binding {
                payer: job.settings.payer.clone(),
                channel_id: channel.clone(),
                genesis: genesis.clone(),
                bound_at: Some(crate::status::format_rfc3339_ms(now_s() * 1000)),
            };
            let text = serde_json::to_string_pretty(&nb).map_err(|e| e.to_string())?;
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            o.open(&path)
                .and_then(|mut f| f.write_all(text.as_bytes()))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            checks.push(json!({"call": "bind_payer", "ok": true, "result": format!("bound to channel {channel}")}));
            b = Some(nb);
        }
        if let Some(why) = core::binding_problem(b.as_ref(), &job.settings.payer, &channel, genesis.as_deref(), &path.to_string_lossy()) {
            return Err(why);
        }
        checks.push(json!({"call": "binding", "ok": true, "result": format!("channel {channel}")}));
        Ok(())
    }

    /// `f` under the relay's lock, or `None` when the relay was stopped: a request that waited for the lock past a
    /// stop decides nothing and writes nothing (a relay started after it owns the folder).
    fn ctx_run<T>(&self, f: impl FnOnce(&mut Relay, &Ctx) -> T) -> Option<T> {
        let chain = self.chain();
        let cosign = self.cosign();
        let store = FileStore(self.dir.join(STATE_FILE));
        let desk_path = self.job.desk_state.clone();
        let desk = move || desk_path.as_deref().map(core::desk_commitments).unwrap_or_default();
        let cx = Ctx { set: &self.job.settings, cli: &cosign, chain: &chain, store: &store, log: &self.log, keys: &UrandomKeys, desk: &desk };
        // a request that panicked must not stop the relay: its lock is taken back
        let mut relay = self.relay.lock().unwrap_or_else(|e| e.into_inner());
        if self.stop.load(Ordering::SeqCst) {
            return None;
        }
        let out = f(&mut relay, &cx);
        *self.snapshot.lock().unwrap() = self.summary(&relay.state, None);
        Some(out)
    }

    /// Waits until no request of this (stopped) relay holds its lock: called before a new relay opens the folder.
    pub fn quiesce(&self) {
        drop(self.relay.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn summary(&self, s: &State, payer: Option<Value>) -> Value {
        let mut by: BTreeMap<&str, usize> = BTreeMap::new();
        for g in s.nullifiers.values() {
            *by.entry(g.status.as_str()).or_default() += 1;
        }
        let unsettled = s.nullifiers.values().filter(|g| matches!(g.status, Status::Pending | Status::Sent | Status::Uncertain | Status::Stale)).count();
        let mut v = json!({"listening": *self.listening.lock().unwrap(), "payer": self.job.settings.payer, "bridge": self.job.settings.bridge,
                           "records": by, "unsettled": unsettled, "in_flight": s.inflight.is_some(),
                           "relayed_24h": s.window.relayed.len(), "burned_24h": s.window.burned.len(),
                           "dry_run": self.job.settings.dry_run, "last": *self.log.last.lock().unwrap(), "checks": self.checks});
        if let Some(p) = payer {
            v["payer_account"] = p;
        }
        v
    }

    /// One reconcile pass (the job's tick): the records settled from the chain, the payer's account read, the
    /// status written.
    pub fn pass(&self) -> Result<Value, String> {
        self.ctx_run(|r, cx| r.reconcile(cx, now_s(), true)).ok_or("the relay was stopped")?;
        let chain = self.chain();
        let payer = match chain.payer_account() {
            Ok(a) => json!({"nonce": a.nonce, "balance": chain.payer_balance().map(|b| b.to_string())}),
            Err(e) => json!({"error": e}),
        };
        let st = {
            let relay = self.relay.lock().unwrap_or_else(|e| e.into_inner());
            if self.stop.load(Ordering::SeqCst) {
                return Err("the relay was stopped".into());
            }
            relay.state.clone()
        };
        let v = self.summary(&st, Some(payer.clone()));
        *self.snapshot.lock().unwrap() = v.clone();
        let _ = write_600(&self.dir.join(STATUS_FILE), serde_json::to_string_pretty(&v).unwrap_or_default().as_bytes());
        match payer.get("error") {
            Some(e) => Err(format!("the payer's account did not read: {}", e.as_str().unwrap_or(""))),
            None => Ok(v),
        }
    }

    pub fn snapshot(&self) -> Value {
        self.snapshot.lock().unwrap().clone()
    }

    /// The stop flag the relay (its listener and its CLI child) ends on.
    pub fn stop_flag(&self) -> &Arc<AtomicBool> {
        &self.stop
    }
}

/// The answer to a request the relay's stop overtook (the listener sends no reply for it).
fn stopping() -> Value {
    json!({"ok": false, "reason": "busy: the relay is stopping; retry", "retry": true})
}

/// The routes, answered by the relay.
struct Front(Arc<Service>);

impl Decide for Front {
    fn info(&self) -> Value {
        let s = &self.0;
        let set = &s.job.settings;
        let mut out = json!({"payer": set.payer, "bridge": set.bridge, "max_gas": set.max_gas, "max_fee": set.max_fee.to_string(), "burns": set.burns});
        // the payer's next key changes with its nonce: kept per nonce; the CLI runs under the relay's lock
        let nonce = core::RelayChain::nonce(&s.chain(), &set.payer).ok();
        let cached = s.info_cache.lock().unwrap().clone().filter(|(n, _)| Some(*n) == nonce).map(|(_, i)| i);
        let info = match cached {
            Some(i) => i,
            None => {
                let i = {
                    let _relay = s.relay.lock().unwrap_or_else(|e| e.into_inner());
                    if s.stop.load(Ordering::SeqCst) {
                        return stopping();
                    }
                    s.cosign().payer_key_info()
                };
                if let (Some(n), true) = (nonce, i.contains_key("PAYER_NEXT_KEY")) {
                    *s.info_cache.lock().unwrap() = Some((n, i.clone()));
                }
                i
            }
        };
        if let Some(k) = info.get("PAYER_NEXT_KEY") {
            out["payer_next_key"] = json!(k);
        }
        if let Some(z) = info.get("ZONE_ID") {
            out["zone_id"] = json!(z);
        }
        out
    }

    fn claim(&self, body: &str, ip: &str) -> Value {
        self.0.ctx_run(|r, cx| r.handle(cx, body, ip, now_s())).unwrap_or_else(stopping)
    }

    fn burn(&self, body: &str, ip: &str) -> Value {
        self.0.ctx_run(|r, cx| r.handle_burn(cx, body, ip, now_s())).unwrap_or_else(stopping)
    }

    fn max_body(&self) -> usize {
        self.0.job.settings.max_body()
    }

    fn busy(&self) -> Value {
        core::busy(&self.0.job.settings)
    }
}
