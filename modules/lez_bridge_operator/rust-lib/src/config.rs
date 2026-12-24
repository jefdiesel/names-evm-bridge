//! Operator configuration parsing, validation, and persistence (`config.json`).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub const JOB_NOOP: &str = "noop";
pub const JOB_PROBE: &str = "probe";
pub const JOB_OUTBOUND_WATCH: &str = "outbound_watch";
pub const JOB_OUTBOUND_PREP: &str = "outbound_prep";
pub const JOB_CLAIM_RELAY: &str = "claim_relay";
pub const KNOWN_JOBS: [&str; 5] = [JOB_NOOP, JOB_PROBE, JOB_OUTBOUND_WATCH, JOB_OUTBOUND_PREP, JOB_CLAIM_RELAY];

pub const DEFAULT_CHAIN_ID: i64 = 11_155_111;
pub const DEFAULT_NOOP_INTERVAL_S: u64 = 5;
pub const DEFAULT_PROBE_INTERVAL_S: u64 = 30;
pub const MIN_INTERVAL_S: u64 = 1;
pub const MAX_INTERVAL_S: u64 = 86_400;

/// outbound_watch: a tick every 3 h (a 24 h contest window gets about 8 looks), at most every 15 min (a tick reads
/// about 1,000 node blocks at one GET a second).
pub const DEFAULT_WATCH_INTERVAL_S: u64 = 10_800;
pub const MIN_WATCH_INTERVAL_S: u64 = 900;
pub const DEFAULT_PAGE_HOURS: f64 = 6.0;
pub const DEFAULT_STALE_HOURS: f64 = 36.0;
/// Sepolia blocks the submit's log is searched back (about 30 h).
pub const DEFAULT_LOOKBACK_BLOCKS: u64 = 9_000;
pub const MAX_LOOKBACK_BLOCKS: u64 = 100_000;
/// N blocks below `latest`: an endpoint without archive state answers calls only on recent blocks.
pub const MAX_BELOW_LATEST: u64 = 1_000;

/// outbound_prep: a tick every hour (an update is prepared once its posts are final, about a day apart), at most
/// every 15 min (a tick reads the channel's final posts at one GET a second).
pub const DEFAULT_PREP_INTERVAL_S: u64 = 3_600;
pub const MIN_PREP_INTERVAL_S: u64 = 900;
/// A step's timeout (the Python's `STEP_TIMEOUT`), and its range.
pub const DEFAULT_STEP_TIMEOUT_S: u64 = 4 * 3_600;
pub const MIN_STEP_TIMEOUT_S: u64 = 60;
pub const MAX_STEP_TIMEOUT_S: u64 = 86_400;

/// claim_relay: a reconcile pass every 15 s (`relayer.py`'s reconcile before each request, at most every 3 s).
pub const DEFAULT_RELAY_INTERVAL_S: u64 = 15;
pub const MIN_RELAY_INTERVAL_S: u64 = 3;

pub const CONFIG_FILE_NAME: &str = "config.json";

pub fn is_known_job(job: &str) -> bool {
    KNOWN_JOBS.contains(&job)
}

pub fn default_interval_s(job: &str) -> Option<u64> {
    match job {
        JOB_NOOP => Some(DEFAULT_NOOP_INTERVAL_S),
        JOB_PROBE => Some(DEFAULT_PROBE_INTERVAL_S),
        JOB_OUTBOUND_WATCH => Some(DEFAULT_WATCH_INTERVAL_S),
        JOB_OUTBOUND_PREP => Some(DEFAULT_PREP_INTERVAL_S),
        JOB_CLAIM_RELAY => Some(DEFAULT_RELAY_INTERVAL_S),
        _ => None,
    }
}

/// A post's MsgId and its L1 slot: where the first update after a deploy starts (the checkpoint's post).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartMsg {
    pub msg: String,
    pub slot: u64,
}

/// outbound_prep's first update: the state file and block files `l1sig genesis` wrote (the Python's `set-genesis
/// --tip --state [--blocks]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisConfig {
    pub tip: u64,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<String>,
}

/// claim_relay's settings (`relayer.py`'s environment): the listener, the chain, the CLI, the payer's wallet, the
/// bridge, and the caps (omitted: `relayer.py`'s defaults, see [`crate::relay::core::Settings::new`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelayConfig {
    /// Loopback `127.0.0.1:PORT` or `[::1]:PORT`: the RPC filter's `--relay` target.
    pub listen: String,
    /// The LEZ sequencer (`http://` loopback): the CLI's `LEZ_BRIDGE_SEQUENCER` and the JSON-RPC reads; it must be
    /// the one `lez_core`'s open wallet reads from.
    pub sequencer: String,
    /// The operator-installed LEZ v0.4.1 `lez-bridge` (absolute).
    pub cli: String,
    /// The payer's wallet: its config and storage files (absolute; any names).
    pub wallet_config: String,
    pub wallet_storage: String,
    /// Base58 account ids (`Public/` taken off).
    pub bridge: String,
    pub token_program: String,
    pub payer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_gas: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fee: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_payer_balance: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_daily_max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_daily_checks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_relays: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_drops: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_reposts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burns: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burn_daily_max: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_daily_burns: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tx_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_queue: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_timeout_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy_retry_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_confirm_blocks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repost_after_blocks: Option<u64>,
    /// The RPC filter's shared secret (a mode-600 file, at least 32 characters): with it, `CF-Connecting-IP` is
    /// believed from the filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_file: Option<String>,
    /// The fee-grants daemon's `state.json` (read only): when set, only desk deposits are relayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desk_state: Option<String>,
    /// A `networks/<name>.json` profile for the CLI (`LEZ_BRIDGE_NETWORK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// Check every request, never `--submit`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dry_run: bool,
    /// Write the payer's chain binding at start when it is missing and the payer's nonce is 0.
    #[serde(default, skip_serializing_if = "is_false")]
    pub bind_payer: bool,
}

/// claim_relay's numbers: name, value, range.
fn relay_numbers(r: &RelayConfig) -> [(&'static str, Option<u64>, u64, u64); 18] {
    [
        ("max_gas", r.max_gas, 1, 100_000_000),
        ("max_fee", r.max_fee, 1, u64::MAX),
        ("min_payer_balance", r.min_payer_balance, 0, u64::MAX),
        ("daily_max", r.daily_max, 0, 1_000_000),
        ("ip_daily_max", r.ip_daily_max, 0, 1_000_000),
        ("ip_daily_checks", r.ip_daily_checks, 0, 1_000_000),
        ("max_relays", r.max_relays, 1, 100),
        ("max_drops", r.max_drops, 1, 100),
        ("retry_after_s", r.retry_after_s, 1, 86_400),
        ("max_reposts", r.max_reposts, 0, 10),
        ("burn_daily_max", r.burn_daily_max, 0, 1_000_000),
        ("ip_daily_burns", r.ip_daily_burns, 0, 1_000_000),
        ("max_tx_bytes", r.max_tx_bytes, 1_024, 65_536),
        ("relay_queue", r.relay_queue, 0, 32),
        ("cli_timeout_s", r.cli_timeout_s, 10, 3_600),
        ("busy_retry_s", r.busy_retry_s, 1, 3_600),
        ("drop_confirm_blocks", r.drop_confirm_blocks, 1, 10_000),
        ("repost_after_blocks", r.repost_after_blocks, 1, 100_000),
    ]
}

/// A base58 32-byte account id, `Public/` taken off.
fn account_id(s: &str) -> String {
    s.trim().trim_start_matches("Public/").to_owned()
}

fn is_loopback_host(h: &str) -> bool {
    h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback())
}

/// claim_relay's own rules (beyond the interval's range).
fn validate_relay(j: &JobConfig, password_file: Option<&str>) -> Result<(), String> {
    let w = "job 'claim_relay'";
    if j.interval_s < MIN_RELAY_INTERVAL_S {
        return Err(format!("{w} interval_s must be at least {MIN_RELAY_INTERVAL_S}, got {}", j.interval_s));
    }
    if j.has_watch_fields() || j.has_prep_only_fields() {
        return Err(format!("{w} takes interval_s, autostart and relay only"));
    }
    let Some(r) = &j.relay else {
        if j.autostart {
            return Err(format!("{w} autostart needs relay (an unconfigured job cannot start)"));
        }
        return Ok(());
    };
    if password_file.is_none() {
        return Err(format!("{w} needs the top-level password_file (the payer wallet's password)"));
    }
    crate::relay::serve::loopback(&r.listen).map_err(|e| format!("{w} relay.{e}"))?;
    let u = crate::outbound::http::parse_url(&r.sequencer).map_err(|e| format!("{w} relay.sequencer: {e}"))?;
    if !is_loopback_host(&u.host) {
        return Err(format!("{w} relay.sequencer must be on loopback (the forwarder for a remote chain), got {:?}", r.sequencer));
    }
    for (name, p) in [("relay.cli", Some(&r.cli)), ("relay.wallet_config", Some(&r.wallet_config)), ("relay.wallet_storage", Some(&r.wallet_storage)),
                      ("relay.auth_file", r.auth_file.as_ref()), ("relay.desk_state", r.desk_state.as_ref()), ("relay.network", r.network.as_ref())] {
        if let Some(p) = p {
            absolute(w, name, p)?;
        }
    }
    if Path::new(&r.wallet_storage).parent().is_none_or(|p| p == Path::new("/")) {
        return Err(format!("{w} relay.wallet_storage must sit in a folder of its own (the payer's binding is kept beside it)"));
    }
    for (name, v) in [("bridge", &r.bridge), ("token_program", &r.token_program), ("payer", &r.payer)] {
        crate::relay::crypto::b58_decode32(&account_id(v)).map_err(|_| format!("{w} relay.{name} must be a base58 account id, got {v:?}"))?;
    }
    if account_id(&r.payer) == account_id(&r.bridge) || account_id(&r.payer) == account_id(&r.token_program) {
        return Err(format!("{w} relay.payer must be an account of its own"));
    }
    for (name, v, lo, hi) in relay_numbers(r) {
        if let Some(v) = v {
            if !(lo..=hi).contains(&v) {
                return Err(format!("{w} relay.{name} must be in {lo}..={hi}, got {v}"));
            }
        }
    }
    Ok(())
}

/// One job's settings. noop and probe take only `interval_s`; the rest is outbound_watch's and outbound_prep's
/// (all optional in config.json; [`JobConfig::watch`] and [`JobConfig::prep`] fill the defaults).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    pub interval_s: u64,
    /// Start this job when the module loads and finds a stored config (default false).
    #[serde(default, skip_serializing_if = "is_false")]
    pub autostart: bool,
    /// The L1SigGate (read only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// The Logos blockchain node's HTTP API (`http://`, no key in it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_url: Option<String>,
    /// The start parent post's slot when no anchor is known for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_slot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_msg: Option<StartMsg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_hours: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_hours: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookback_blocks: Option<u64>,
    /// `"finalized"` (default) or `{"below_latest": N}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eth_finality: Option<Value>,
    /// outbound_prep: a LEZ sequencer's JSON-RPC (`http://`, the loopback forwarder for the public testnet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lez_rpc: Option<String>,
    /// outbound_prep: the operator-installed `outbound_host` and `l1sig` (absolute paths), and optionally the
    /// deploy's guest ELF.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub l1sig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genesis: Option<GenesisConfig>,
    /// outbound_prep: the last LEZ block an update must cover (default: as far as final posts allow).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_hours: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_timeout_s: Option<u64>,
    /// claim_relay's settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<RelayConfig>,
}

impl JobConfig {
    pub fn every(interval_s: u64) -> Self {
        Self {
            interval_s,
            autostart: false,
            gate: None,
            node_url: None,
            start_slot: None,
            start_msg: None,
            page_hours: None,
            stale_hours: None,
            lookback_blocks: None,
            eth_finality: None,
            lez_rpc: None,
            outbound_host: None,
            l1sig: None,
            elf: None,
            genesis: None,
            cover: None,
            min_hours: None,
            step_timeout_s: None,
            relay: None,
        }
    }

    /// claim_relay's settings with the defaults filled in, or `None` while `relay` is not configured.
    pub fn relay(&self) -> Option<crate::relay::service::RelayJob> {
        use crate::relay::core::Settings;
        use std::path::PathBuf;
        let r = self.relay.as_ref()?;
        let mut s = Settings::new(&account_id(&r.payer), &account_id(&r.bridge));
        let n = |v: Option<u64>, d: usize| v.map_or(d, |v| usize::try_from(v).unwrap_or(usize::MAX));
        let c = |v: Option<u64>, d: u32| v.map_or(d, |v| u32::try_from(v).unwrap_or(u32::MAX));
        s.max_gas = r.max_gas.unwrap_or(s.max_gas);
        s.max_fee = r.max_fee.unwrap_or(s.max_fee);
        s.min_payer_balance = r.min_payer_balance.map_or(s.min_payer_balance, u128::from);
        s.daily_max = n(r.daily_max, s.daily_max);
        s.ip_daily_max = n(r.ip_daily_max, s.ip_daily_max);
        s.ip_daily_checks = n(r.ip_daily_checks, s.ip_daily_checks);
        s.max_relays = c(r.max_relays, s.max_relays);
        s.max_drops = c(r.max_drops, s.max_drops);
        s.retry_after_s = r.retry_after_s.unwrap_or(s.retry_after_s);
        s.max_reposts = c(r.max_reposts, s.max_reposts);
        s.burns = r.burns.unwrap_or(s.burns);
        s.burn_daily_max = n(r.burn_daily_max, s.burn_daily_max);
        s.ip_daily_burns = n(r.ip_daily_burns, s.ip_daily_burns);
        s.max_tx_bytes = n(r.max_tx_bytes, s.max_tx_bytes);
        s.busy_retry_s = r.busy_retry_s.unwrap_or(s.busy_retry_s);
        s.drop_confirm_blocks = r.drop_confirm_blocks.unwrap_or(s.drop_confirm_blocks);
        s.repost_after_blocks = r.repost_after_blocks.unwrap_or(s.repost_after_blocks);
        s.dry_run = r.dry_run;
        s.desk_only = r.desk_state.is_some();
        Some(crate::relay::service::RelayJob {
            listen: r.listen.clone(),
            sequencer: r.sequencer.trim_end_matches('/').to_owned(),
            cli: PathBuf::from(&r.cli),
            wallet_config: PathBuf::from(&r.wallet_config),
            wallet_storage: PathBuf::from(&r.wallet_storage),
            network: r.network.as_ref().map(PathBuf::from),
            auth_file: r.auth_file.as_ref().map(PathBuf::from),
            desk_state: r.desk_state.as_ref().map(PathBuf::from),
            token_program: account_id(&r.token_program),
            settings: s,
            queue: n(r.relay_queue, 2),
            cli_timeout: std::time::Duration::from_secs(r.cli_timeout_s.unwrap_or(180)),
            bind_payer: r.bind_payer,
        })
    }

    /// Settings only outbound_watch takes.
    fn has_watch_only_fields(&self) -> bool {
        self.page_hours.is_some() || self.stale_hours.is_some() || self.lookback_blocks.is_some()
    }

    /// Settings only outbound_prep takes.
    fn has_prep_only_fields(&self) -> bool {
        self.lez_rpc.is_some()
            || self.outbound_host.is_some()
            || self.l1sig.is_some()
            || self.elf.is_some()
            || self.genesis.is_some()
            || self.cover.is_some()
            || self.min_hours.is_some()
            || self.step_timeout_s.is_some()
    }

    /// outbound_prep's settings with the defaults filled in, or `None` while gate, node_url, lez_rpc, outbound_host
    /// and l1sig are not all configured. `watch_dir` is the module's outbound_watch folder.
    pub fn prep(&self, watch_dir: Option<std::path::PathBuf>) -> Option<crate::outbound::prep::PrepConfig> {
        use std::path::PathBuf;
        Some(crate::outbound::prep::PrepConfig {
            gate: self.gate.clone()?,
            node_url: self.node_url.clone()?,
            lez_rpc: self.lez_rpc.clone()?,
            outbound_host: PathBuf::from(self.outbound_host.clone()?),
            l1sig: PathBuf::from(self.l1sig.clone()?),
            elf: self.elf.clone().map(PathBuf::from),
            genesis: self.genesis.as_ref().map(|g| crate::outbound::prep::Genesis {
                tip: g.tip,
                state: PathBuf::from(&g.state),
                blocks: g.blocks.as_ref().map(PathBuf::from),
            }),
            start_msg: self.start_msg.as_ref().map(|m| (m.msg.clone(), m.slot)),
            start_slot: self.start_slot,
            cover: self.cover,
            min_hours: self.min_hours.unwrap_or(0.0),
            step_timeout: std::time::Duration::from_secs(self.step_timeout_s.unwrap_or(DEFAULT_STEP_TIMEOUT_S)),
            finality: self.eth_finality.as_ref().map(|v| parse_finality(v).expect("validated")).unwrap_or_default(),
            watch_dir,
            rpc_pause: crate::outbound::gate::CALL_PAUSE,
        })
    }

    fn has_watch_fields(&self) -> bool {
        self.gate.is_some()
            || self.node_url.is_some()
            || self.start_slot.is_some()
            || self.start_msg.is_some()
            || self.page_hours.is_some()
            || self.stale_hours.is_some()
            || self.lookback_blocks.is_some()
            || self.eth_finality.is_some()
    }

    /// outbound_watch's settings with the defaults filled in, or `None` while no gate and node are configured.
    pub fn watch(&self) -> Option<crate::outbound::watch::WatchConfig> {
        let (gate, node_url) = (self.gate.clone()?, self.node_url.clone()?);
        Some(crate::outbound::watch::WatchConfig {
            gate,
            node_url,
            start_slot: self.start_slot,
            start_msg: self.start_msg.as_ref().map(|m| (m.msg.clone(), m.slot)),
            page_hours: self.page_hours.unwrap_or(DEFAULT_PAGE_HOURS),
            stale_hours: self.stale_hours.unwrap_or(DEFAULT_STALE_HOURS),
            lookback_blocks: self.lookback_blocks.unwrap_or(DEFAULT_LOOKBACK_BLOCKS),
            eth_finality: self
                .eth_finality
                .as_ref()
                .map(|v| parse_finality(v).expect("validated"))
                .unwrap_or_default(),
        })
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// `"finalized"` or `{"below_latest": N}`.
pub fn parse_finality(v: &Value) -> Result<crate::outbound::gate::Finality, String> {
    use crate::outbound::gate::Finality;
    match v {
        Value::String(s) if s == "finalized" => Ok(Finality::Finalized),
        Value::Object(o) if o.len() == 1 && o.contains_key("below_latest") => match o["below_latest"].as_u64() {
            Some(n) if n <= MAX_BELOW_LATEST => Ok(Finality::BelowLatest(n)),
            _ => Err(format!("eth_finality.below_latest must be an integer in 0..={MAX_BELOW_LATEST}")),
        },
        _ => Err(r#"eth_finality must be "finalized" or {"below_latest": N}"#.to_string()),
    }
}

fn is_hex_of(s: &str, bytes: usize) -> bool {
    s.len() == 2 + 2 * bytes && s.starts_with("0x") && s[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn hours_ok(name: &str, v: Option<f64>) -> Result<(), String> {
    match v {
        Some(h) if !(h.is_finite() && h > 0.0 && h <= 1_000.0) => {
            Err(format!("job 'outbound_watch' {name} must be a number of hours in (0, 1000], got {h}"))
        }
        _ => Ok(()),
    }
}

fn absolute(w: &str, name: &str, p: &str) -> Result<(), String> {
    if p.is_empty() || p.contains('\0') || !Path::new(p).is_absolute() {
        return Err(format!("{w} {name} must be an absolute path, got '{p}'"));
    }
    Ok(())
}

/// outbound_prep's own rules (beyond the interval's range).
fn validate_prep(j: &JobConfig) -> Result<(), String> {
    let w = "job 'outbound_prep'";
    if j.interval_s < MIN_PREP_INTERVAL_S {
        return Err(format!(
            "{w} interval_s must be at least {MIN_PREP_INTERVAL_S} (a tick reads the channel's final posts at one GET \
             a second), got {}",
            j.interval_s
        ));
    }
    if j.has_watch_only_fields() {
        return Err(format!("{w} does not take page_hours, stale_hours or lookback_blocks (outbound_watch's)"));
    }
    let need = [&j.gate, &j.node_url, &j.lez_rpc, &j.outbound_host, &j.l1sig];
    let given = need.iter().filter(|x| x.is_some()).count();
    let together = "gate, node_url, lez_rpc, outbound_host and l1sig";
    if given > 0 && given < need.len() {
        return Err(format!("{w} needs {together} together"));
    }
    if given == 0 && (j.has_watch_fields() || j.has_prep_only_fields()) {
        return Err(format!("{w}: give {together} with its other settings"));
    }
    if given == 0 && j.autostart {
        return Err(format!("{w} autostart needs {together} (an unconfigured job cannot start)"));
    }
    if let Some(g) = &j.gate {
        if !is_hex_of(g, 20) {
            return Err(format!("{w} gate must be a 0x-prefixed 20-byte address, got '{g}'"));
        }
    }
    if let Some(u) = &j.node_url {
        crate::outbound::http::parse_url(u).map_err(|e| format!("{w} node_url: {e}"))?;
    }
    if let Some(u) = &j.lez_rpc {
        crate::outbound::http::parse_url(u).map_err(|e| format!("{w} lez_rpc: {e}"))?;
    }
    for (name, p) in [("outbound_host", &j.outbound_host), ("l1sig", &j.l1sig), ("elf", &j.elf)] {
        if let Some(p) = p {
            absolute(w, name, p)?;
        }
    }
    if let Some(g) = &j.genesis {
        absolute(w, "genesis.state", &g.state)?;
        if let Some(b) = &g.blocks {
            absolute(w, "genesis.blocks", b)?;
        }
    }
    if let Some(m) = &j.start_msg {
        if !is_hex_of(&m.msg, 32) {
            return Err(format!("{w} start_msg.msg must be a 0x-prefixed 32-byte MsgId"));
        }
    }
    if let Some(h) = j.min_hours {
        if !(h.is_finite() && (0.0..=1_000.0).contains(&h)) {
            return Err(format!("{w} min_hours must be a number of hours in [0, 1000], got {h}"));
        }
    }
    if let Some(t) = j.step_timeout_s {
        if !(MIN_STEP_TIMEOUT_S..=MAX_STEP_TIMEOUT_S).contains(&t) {
            return Err(format!(
                "{w} step_timeout_s must be in {MIN_STEP_TIMEOUT_S}..={MAX_STEP_TIMEOUT_S}, got {t}"
            ));
        }
    }
    if let Some(f) = &j.eth_finality {
        parse_finality(f).map_err(|e| format!("{w} {e}"))?;
    }
    Ok(())
}

/// outbound_watch's own rules (beyond the interval's range).
fn validate_watch(j: &JobConfig) -> Result<(), String> {
    let w = "job 'outbound_watch'";
    if j.has_prep_only_fields() {
        return Err(format!(
            "{w} does not take lez_rpc, outbound_host, l1sig, elf, genesis, cover, min_hours or step_timeout_s \
             (outbound_prep's)"
        ));
    }
    if j.interval_s < MIN_WATCH_INTERVAL_S {
        return Err(format!(
            "{w} interval_s must be at least {MIN_WATCH_INTERVAL_S} (a tick reads about 1,000 node blocks at one GET a \
             second), got {}",
            j.interval_s
        ));
    }
    match (&j.gate, &j.node_url) {
        (Some(_), None) | (None, Some(_)) => return Err(format!("{w} needs gate and node_url together")),
        (None, None) if j.has_watch_fields() => {
            return Err(format!("{w}: give gate and node_url with its other settings"))
        }
        (None, None) if j.autostart => {
            return Err(format!("{w} autostart needs gate and node_url (an unconfigured job cannot start)"))
        }
        _ => {}
    }
    if let Some(g) = &j.gate {
        if !is_hex_of(g, 20) {
            return Err(format!("{w} gate must be a 0x-prefixed 20-byte address, got '{g}'"));
        }
    }
    if let Some(u) = &j.node_url {
        crate::outbound::http::parse_url(u).map_err(|e| format!("{w} node_url: {e}"))?;
    }
    if let Some(m) = &j.start_msg {
        if !is_hex_of(&m.msg, 32) {
            return Err(format!("{w} start_msg.msg must be a 0x-prefixed 32-byte MsgId"));
        }
    }
    hours_ok("page_hours", j.page_hours)?;
    hours_ok("stale_hours", j.stale_hours)?;
    if let Some(n) = j.lookback_blocks {
        if n == 0 || n > MAX_LOOKBACK_BLOCKS {
            return Err(format!("{w} lookback_blocks must be in 1..={MAX_LOOKBACK_BLOCKS}, got {n}"));
        }
    }
    if let Some(f) = &j.eth_finality {
        parse_finality(f).map_err(|e| format!("{w} {e}"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorConfig {
    pub chain_id: i64,
    pub jobs: BTreeMap<String, JobConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_file: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJobConfig {
    interval_s: Option<i64>,
    #[serde(default)]
    autostart: Option<bool>,
    #[serde(default)]
    gate: Option<String>,
    #[serde(default)]
    node_url: Option<String>,
    #[serde(default)]
    start_slot: Option<u64>,
    #[serde(default)]
    start_msg: Option<StartMsg>,
    #[serde(default)]
    page_hours: Option<f64>,
    #[serde(default)]
    stale_hours: Option<f64>,
    #[serde(default)]
    lookback_blocks: Option<u64>,
    #[serde(default)]
    eth_finality: Option<Value>,
    #[serde(default)]
    lez_rpc: Option<String>,
    #[serde(default)]
    outbound_host: Option<String>,
    #[serde(default)]
    l1sig: Option<String>,
    #[serde(default)]
    elf: Option<String>,
    #[serde(default)]
    genesis: Option<GenesisConfig>,
    #[serde(default)]
    cover: Option<u64>,
    #[serde(default)]
    min_hours: Option<f64>,
    #[serde(default)]
    step_timeout_s: Option<u64>,
    #[serde(default)]
    relay: Option<RelayConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOperatorConfig {
    chain_id: Option<i64>,
    jobs: Option<BTreeMap<String, RawJobConfig>>,
    password_file: Option<String>,
}

impl Default for OperatorConfig {
    fn default() -> Self {
        let mut jobs = BTreeMap::new();
        jobs.insert(
            JOB_NOOP.to_string(),
            JobConfig::every(DEFAULT_NOOP_INTERVAL_S),
        );
        jobs.insert(
            JOB_PROBE.to_string(),
            JobConfig::every(DEFAULT_PROBE_INTERVAL_S),
        );
        jobs.insert(
            JOB_OUTBOUND_WATCH.to_string(),
            JobConfig::every(DEFAULT_WATCH_INTERVAL_S),
        );
        jobs.insert(
            JOB_OUTBOUND_PREP.to_string(),
            JobConfig::every(DEFAULT_PREP_INTERVAL_S),
        );
        jobs.insert(JOB_CLAIM_RELAY.to_string(), JobConfig::every(DEFAULT_RELAY_INTERVAL_S));
        Self {
            chain_id: DEFAULT_CHAIN_ID,
            jobs,
            password_file: None,
        }
    }
}

impl OperatorConfig {
    /// Parse JSON and validate all fields, rejecting unknown keys, out-of-range intervals,
    /// unknown job names, non-positive chain IDs, and relative password_file paths.
    pub fn parse_and_validate(json_str: &str) -> Result<Self, String> {
        let raw: RawOperatorConfig = serde_json::from_str(json_str)
            .map_err(|e| format!("invalid config JSON: {e}"))?;

        let chain_id = raw.chain_id.unwrap_or(DEFAULT_CHAIN_ID);
        if chain_id <= 0 {
            return Err(format!("chain_id must be positive, got {chain_id}"));
        }

        let mut cfg = OperatorConfig {
            chain_id,
            ..OperatorConfig::default()
        };

        let mut pending_relay = None;
        if let Some(raw_jobs) = raw.jobs {
            for (name, raw) in raw_jobs {
                if !is_known_job(&name) {
                    return Err(format!("unknown job '{name}'"));
                }
                let interval_s = match raw.interval_s {
                    Some(i) => i,
                    None if name == JOB_OUTBOUND_WATCH => DEFAULT_WATCH_INTERVAL_S as i64,
                    None if name == JOB_OUTBOUND_PREP => DEFAULT_PREP_INTERVAL_S as i64,
                    None if name == JOB_CLAIM_RELAY => DEFAULT_RELAY_INTERVAL_S as i64,
                    None => return Err(format!("job '{name}' needs interval_s")),
                };
                if interval_s < MIN_INTERVAL_S as i64 || interval_s > MAX_INTERVAL_S as i64 {
                    return Err(format!(
                        "job '{name}' interval_s must be in {}..={}, got {}",
                        MIN_INTERVAL_S, MAX_INTERVAL_S, interval_s
                    ));
                }
                let job = JobConfig {
                    interval_s: interval_s as u64,
                    autostart: raw.autostart.unwrap_or(false),
                    gate: raw.gate,
                    node_url: raw.node_url,
                    start_slot: raw.start_slot,
                    start_msg: raw.start_msg,
                    page_hours: raw.page_hours,
                    stale_hours: raw.stale_hours,
                    lookback_blocks: raw.lookback_blocks,
                    eth_finality: raw.eth_finality,
                    lez_rpc: raw.lez_rpc,
                    outbound_host: raw.outbound_host,
                    l1sig: raw.l1sig,
                    elf: raw.elf,
                    genesis: raw.genesis,
                    cover: raw.cover,
                    min_hours: raw.min_hours,
                    step_timeout_s: raw.step_timeout_s,
                    relay: raw.relay,
                };
                if job.relay.is_some() && name != JOB_CLAIM_RELAY {
                    return Err(format!("job '{name}' does not take relay (claim_relay's)"));
                }
                if name == JOB_CLAIM_RELAY {
                    pending_relay = Some(job.clone());
                } else if name == JOB_OUTBOUND_WATCH {
                    validate_watch(&job)?;
                } else if name == JOB_OUTBOUND_PREP {
                    validate_prep(&job)?;
                } else if job.has_watch_fields() || job.has_prep_only_fields() {
                    return Err(format!("job '{name}' takes only interval_s"));
                }
                cfg.jobs.insert(name, job);
            }
        }

        if let Some(pw_path) = raw.password_file {
            if pw_path.is_empty() {
                return Err("password_file must not be empty".to_string());
            }
            if pw_path.contains('\0') {
                return Err("password_file must not contain NUL bytes".to_string());
            }
            if !Path::new(&pw_path).is_absolute() {
                return Err(format!("password_file must be an absolute path: '{pw_path}'"));
            }
            cfg.password_file = Some(pw_path);
        }
        // claim_relay needs the top-level password_file: checked once both are read
        if let Some(job) = pending_relay {
            validate_relay(&job, cfg.password_file.as_deref())?;
        }

        Ok(cfg)
    }

    pub fn interval_s(&self, job: &str) -> Option<u64> {
        self.jobs.get(job).map(|j| j.interval_s)
    }

    pub fn password_file_set(&self) -> bool {
        self.password_file.is_some()
    }

    /// The checks on the files the config names (beyond their paths): the password file must be a regular file of
    /// the module's user that its group and others can neither read nor write ([`crate::secret`]). Metadata only.
    pub fn check_files(&self) -> Result<(), String> {
        if let Some(p) = &self.password_file {
            crate::secret::check_password_file(Path::new(p))?;
        }
        Ok(())
    }

    /// The jobs marked `autostart`, in name order.
    pub fn autostart_jobs(&self) -> Vec<String> {
        self.jobs.iter().filter(|(_, j)| j.autostart).map(|(n, _)| n.clone()).collect()
    }

    /// Public view safe for method responses and logs: never exposes password file content.
    pub fn redacted_view(&self) -> Value {
        json!({
            "chain_id": self.chain_id,
            "jobs": self.jobs,
            "password_file_set": self.password_file_set(),
        })
    }

    /// Persist `config.json` atomically into `dir`. Never reads `password_file`.
    pub fn save_to_dir(&self, dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create persistence dir: {e}"))?;
        let data = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize config: {e}"))?;
        let target = dir.join(CONFIG_FILE_NAME);
        let tmp = dir.join(format!("{CONFIG_FILE_NAME}.tmp.{}", std::process::id()));
        fs::write(&tmp, data).map_err(|e| format!("failed to write temp config: {e}"))?;
        fs::rename(&tmp, &target).map_err(|e| format!("failed to replace config.json: {e}"))?;
        Ok(())
    }

    /// Load and validate `config.json` from `dir` (its password file checked too), returning `Ok(None)` if absent.
    pub fn load_from_dir(dir: &Path) -> Result<Option<Self>, String> {
        let path = dir.join(CONFIG_FILE_NAME);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read config.json: {e}"))?;
        let cfg = Self::parse_and_validate(&raw)?;
        cfg.check_files()
            .map_err(|e| format!("the stored config.json is not applied: {e}"))?;
        Ok(Some(cfg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_full_config() {
        let json = r#"{
            "chain_id": 11155111,
            "jobs": {
                "noop": {"interval_s": 5},
                "probe": {"interval_s": 30}
            },
            "password_file": "/etc/lez/operator.pw"
        }"#;
        let cfg = OperatorConfig::parse_and_validate(json).unwrap();
        assert_eq!(cfg.chain_id, 11155111);
        assert_eq!(cfg.interval_s("noop"), Some(5));
        assert_eq!(cfg.interval_s("probe"), Some(30));
        assert!(cfg.password_file_set());
    }

    #[test]
    fn accepts_boundary_intervals_and_omitted_optional_fields() {
        let json = r#"{
            "chain_id": 1,
            "jobs": {
                "noop": {"interval_s": 1},
                "probe": {"interval_s": 86400}
            }
        }"#;
        let cfg = OperatorConfig::parse_and_validate(json).unwrap();
        assert_eq!(cfg.chain_id, 1);
        assert_eq!(cfg.interval_s("noop"), Some(1));
        assert_eq!(cfg.interval_s("probe"), Some(86400));
        assert!(!cfg.password_file_set());
    }

    #[test]
    fn refuses_unknown_top_level_and_job_keys() {
        assert!(OperatorConfig::parse_and_validate(
            r#"{"chain_id": 1, "extra": true}"#
        )
        .is_err());
        assert!(OperatorConfig::parse_and_validate(
            r#"{"chain_id": 1, "jobs": {"noop": {"interval_s": 5, "foo": 1}}}"#
        )
        .is_err());
    }

    #[test]
    fn refuses_out_of_range_intervals() {
        for bad in [-5_i64, 0, 86_401] {
            let s = format!(r#"{{"chain_id": 1, "jobs": {{"noop": {{"interval_s": {bad}}}}}}}"#);
            let err = OperatorConfig::parse_and_validate(&s).unwrap_err();
            assert!(err.contains("interval_s"), "unexpected err for {bad}: {err}");
        }
    }

    #[test]
    fn refuses_unknown_job_name() {
        let err = OperatorConfig::parse_and_validate(
            r#"{"chain_id": 1, "jobs": {"relayer": {"interval_s": 10}}}"#,
        )
        .unwrap_err();
        assert!(err.contains("unknown job"), "unexpected err: {err}");
    }

    #[test]
    fn refuses_relative_or_empty_password_file() {
        for bad in ["", "secret.txt", "./secret.txt", "../secret.txt", "a/b/c"] {
            let s = format!(r#"{{"chain_id": 1, "password_file": "{bad}"}}"#);
            assert!(
                OperatorConfig::parse_and_validate(&s).is_err(),
                "expected refusal for '{bad}'"
            );
        }
    }

    #[test]
    fn the_password_file_is_checked_at_load_too() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("lez_op_cfg_pw_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pw = dir.join("operator.pw");
        fs::write(&pw, "x").unwrap();
        fs::set_permissions(&pw, fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = OperatorConfig::parse_and_validate(&format!(r#"{{"chain_id": 1, "password_file": "{}"}}"#, pw.display()))
            .unwrap();
        cfg.check_files().unwrap();
        cfg.save_to_dir(&dir).unwrap();
        assert_eq!(OperatorConfig::load_from_dir(&dir).unwrap().unwrap(), cfg);
        fs::set_permissions(&pw, fs::Permissions::from_mode(0o644)).unwrap();
        let e = OperatorConfig::load_from_dir(&dir).unwrap_err();
        assert!(e.contains("not applied") && e.contains(&format!("chmod 600 {}", pw.display())), "{e}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autostart_is_per_job_off_by_default_and_kept_on_save() {
        let c = OperatorConfig::parse_and_validate(
            r#"{"chain_id": 1, "jobs": {"noop": {"interval_s": 5, "autostart": true}, "probe": {"interval_s": 30}}}"#,
        )
        .unwrap();
        assert_eq!(c.autostart_jobs(), vec!["noop".to_string()]);
        let saved = serde_json::to_value(&c).unwrap();
        assert_eq!(saved["jobs"]["noop"]["autostart"], true);
        assert!(saved["jobs"]["probe"].get("autostart").is_none(), "false is not written");
        assert!(OperatorConfig::default().autostart_jobs().is_empty());
        let e = OperatorConfig::parse_and_validate(r#"{"chain_id": 1, "jobs": {"noop": {"interval_s": 5, "autostart": 1}}}"#)
            .unwrap_err();
        assert!(e.contains("invalid config"), "{e}");
        let e = OperatorConfig::parse_and_validate(r#"{"chain_id": 1, "jobs": {"outbound_watch": {"autostart": true}}}"#)
            .unwrap_err();
        assert!(e.contains("autostart needs gate and node_url"), "{e}");
        let ok = OperatorConfig::parse_and_validate(&format!(
            r#"{{"chain_id": 1, "jobs": {{"outbound_watch": {{"gate": "{GATE}", "node_url": "http://n:1", "autostart": true}}}}}}"#
        ))
        .unwrap();
        assert_eq!(ok.autostart_jobs(), vec!["outbound_watch".to_string()]);
    }

    #[test]
    fn flake_builds_for_the_mac_and_both_linux_systems() {
        let flake = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../flake.nix")).unwrap();
        let line = flake.lines().find(|l| l.contains("forAllSystems = f:")).expect("the systems line");
        for sys in ["\"aarch64-darwin\"", "\"x86_64-linux\"", "\"aarch64-linux\""] {
            assert!(line.contains(sys), "{sys} missing from: {line}");
        }
    }

    /// The service installer (`service/install_service.py`) checks stored configs and password files by this
    /// module's rules: its job lists and its mask must stay those of `KNOWN_JOBS` and `secret.rs`.
    #[test]
    fn the_service_installer_keeps_the_module_rules() {
        let py = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../service/install_service.py")).unwrap();
        let tuple = |names: &[&str]| format!("({})", names.iter().map(|n| format!("\"{n}\"")).collect::<Vec<_>>().join(", "));
        assert!(py.contains(&format!("KNOWN_JOBS = {}", tuple(&KNOWN_JOBS))), "KNOWN_JOBS differs from config.rs");
        let no_key: Vec<&str> = KNOWN_JOBS.iter().copied().filter(|j| *j != JOB_CLAIM_RELAY).collect();
        assert!(py.contains(&format!("NO_KEY_JOBS = {}", tuple(&no_key))), "NO_KEY_JOBS: every job but claim_relay");
        assert!(py.contains(&format!("OPERATOR_PW_MASK = 0o{:03o}", crate::secret::GROUP_OTHER_RW)), "the mask of secret.rs");
        for role in ["\"watch\"", "\"relay\"", "\"follower\""] {
            assert!(py.contains(role), "role {role}");
        }
    }

    /// The stored configs `service/test_install_service.py` checks are the files this module writes
    /// (`parse_and_validate` then `save_to_dir`): every job kept with its default, as on the test machine. Regenerate them with
    /// `LEZ_SERVICE_FIXTURES_WRITE=1 cargo test the_service_fixtures`.
    #[test]
    fn the_service_fixtures_are_what_the_module_writes() {
        let relay = r#""claim_relay": {"interval_s": 15, "autostart": true, "relay": {"listen": "127.0.0.1:3297",
            "sequencer": "http://127.0.0.1:16760/", "cli": "/opt/lez/lez-bridge", "wallet_config": "/w/send/config",
            "wallet_storage": "/w/send/st", "bridge": "cGfHiC6Kgg3FpFZvgwGcswsCRtp4aBP2fzuXRQPizuN",
            "token_program": "YMN9Qj5jPNp7j14VPcML1B6xGgcPWVZUGLFU3Mnyfaf",
            "payer": "Public/AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ"}}"#;
        let watch = r#""outbound_watch": {"gate": "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a", "node_url": "http://127.0.0.1:18080""#;
        let cases = [
            // SERVICE-RUN.sh's configure, word for word
            ("watch-noop", r#"{"chain_id":11155111,"jobs":{"noop":{"interval_s":5,"autostart":true}}}"#.to_owned()),
            ("watch-outbound", format!(r#"{{"chain_id": 11155111, "jobs": {{{watch}, "autostart": true}}}}}}"#)),
            ("relay", format!(r#"{{"chain_id": 11155111, "password_file": "/w/pw", "jobs": {{{relay}}}}}"#)),
            // claim_relay set up beside an outbound_watch with its settings (not autostart)
            ("relay-and-watch", format!(r#"{{"chain_id": 11155111, "password_file": "/w/pw", "jobs": {{{relay}, {watch}}}}}}}"#)),
            // noop by autostart beside a claim_relay set up but not marked autostart
            ("watch-and-relay", format!(
                r#"{{"chain_id": 11155111, "password_file": "/w/pw", "jobs": {{"noop": {{"interval_s": 5, "autostart": true}}, {}}}}}"#,
                relay.replace(r#""autostart": true, "#, "")
            )),
        ];
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../service/testdata");
        let write = std::env::var("LEZ_SERVICE_FIXTURES_WRITE").is_ok_and(|v| v == "1");
        let tmp = std::env::temp_dir().join(format!("lez_op_cfg_fixtures_{}", std::process::id()));
        for (name, input) in &cases {
            let cfg = OperatorConfig::parse_and_validate(input).unwrap_or_else(|e| panic!("{name}: {e}"));
            let dir = tmp.join(name);
            cfg.save_to_dir(&dir).unwrap();
            let written = fs::read_to_string(dir.join(CONFIG_FILE_NAME)).unwrap() + "\n";
            let path = fixtures.join(format!("{name}.config.json"));
            if write {
                fs::create_dir_all(&fixtures).unwrap();
                fs::write(&path, &written).unwrap();
            }
            let stored = fs::read_to_string(&path).unwrap_or_default();
            assert_eq!(stored, written, "{} is not what the module writes now: LEZ_SERVICE_FIXTURES_WRITE=1 cargo test \
                                         the_service_fixtures", path.display());
            let v: Value = serde_json::from_str(&written).unwrap();
            for job in KNOWN_JOBS {
                assert!(v["jobs"][job]["interval_s"].is_u64(), "{name}: every job is stored, {job} with its default");
            }
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn refuses_non_positive_chain_id() {
        assert!(OperatorConfig::parse_and_validate(r#"{"chain_id": 0}"#).is_err());
        assert!(OperatorConfig::parse_and_validate(r#"{"chain_id": -1}"#).is_err());
    }

    const GATE: &str = "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a";

    fn watch_cfg(extra: &str) -> Result<OperatorConfig, String> {
        OperatorConfig::parse_and_validate(&format!(
            r#"{{"chain_id": 11155111, "jobs": {{"outbound_watch": {{"gate": "{GATE}", "node_url": "http://127.0.0.1:18080"{extra}}}}}}}"#
        ))
    }

    #[test]
    fn outbound_watch_defaults_and_a_full_block() {
        let d = OperatorConfig::default();
        assert_eq!(d.interval_s("outbound_watch"), Some(10_800));
        assert!(d.jobs["outbound_watch"].watch().is_none(), "unconfigured until gate and node_url are given");
        let c = watch_cfg("").unwrap();
        let w = c.jobs["outbound_watch"].watch().unwrap();
        assert_eq!(c.interval_s("outbound_watch"), Some(10_800));
        assert_eq!((w.page_hours, w.stale_hours, w.lookback_blocks), (6.0, 36.0, 9_000));
        assert_eq!(w.eth_finality, crate::outbound::gate::Finality::Finalized);
        let c = watch_cfg(&format!(
            r#", "interval_s": 3600, "start_msg": {{"msg": "0x{}", "slot": 6258563}}, "start_slot": 6258000,
               "page_hours": 4.5, "stale_hours": 48, "lookback_blocks": 20000, "eth_finality": {{"below_latest": 64}}"#,
            "ab".repeat(32)
        ))
        .unwrap();
        let w = c.jobs["outbound_watch"].watch().unwrap();
        assert_eq!(w.start_msg, Some((format!("0x{}", "ab".repeat(32)), 6_258_563)));
        assert_eq!((w.start_slot, w.page_hours, w.stale_hours, w.lookback_blocks), (Some(6_258_000), 4.5, 48.0, 20_000));
        assert_eq!(w.eth_finality, crate::outbound::gate::Finality::BelowLatest(64));
        // saved and loaded again as it was given
        let dir = std::env::temp_dir().join(format!("lez_op_cfg_watch_{}", std::process::id()));
        c.save_to_dir(&dir).unwrap();
        assert_eq!(OperatorConfig::load_from_dir(&dir).unwrap().unwrap(), c);
        let _ = fs::remove_dir_all(&dir);
        // an older config.json without the block still loads
        let old = OperatorConfig::parse_and_validate(r#"{"chain_id": 1, "jobs": {"noop": {"interval_s": 5}}}"#).unwrap();
        assert_eq!(old.interval_s("outbound_watch"), Some(10_800));
    }

    #[test]
    fn outbound_watch_refusals() {
        for (extra, why) in [
            (r#", "interval_s": 600"#, "at least 900"),
            (r#", "eth_finality": "latest""#, "eth_finality"),
            (r#", "eth_finality": {"below_latest": 5000}"#, "below_latest"),
            (r#", "page_hours": 0"#, "page_hours"),
            (r#", "stale_hours": -1"#, "stale_hours"),
            (r#", "lookback_blocks": 0"#, "lookback_blocks"),
            (r#", "start_msg": {"msg": "0x12", "slot": 1}"#, "start_msg"),
            (r#", "start_msg": {"msg": "0x12", "slot": 1, "x": 2}"#, "invalid config"),
            (r#", "relay": true"#, "invalid config"),
        ] {
            let e = watch_cfg(extra).unwrap_err();
            assert!(e.contains(why), "{extra}: {e}");
        }
        for (block, why) in [
            (format!(r#"{{"gate": "{GATE}"}}"#), "together"),
            (r#"{"node_url": "http://node:8080"}"#.to_string(), "together"),
            (r#"{"page_hours": 3}"#.to_string(), "give gate and node_url"),
            (r#"{"gate": "0x9a", "node_url": "http://node:8080"}"#.to_string(), "20-byte address"),
            (format!(r#"{{"gate": "{GATE}", "node_url": "https://node:8080"}}"#), "https"),
            (format!(r#"{{"gate": "{GATE}", "node_url": "http://user:pw@node:8080"}}"#), "user info"),
            (format!(r#"{{"gate": "{GATE}", "node_url": "http://node:8080/?key=1"}}"#), "query"),
        ] {
            let e = OperatorConfig::parse_and_validate(&format!(r#"{{"chain_id": 1, "jobs": {{"outbound_watch": {block}}}}}"#))
                .unwrap_err();
            assert!(e.contains(why), "{block}: {e}");
        }
        let e = OperatorConfig::parse_and_validate(&format!(r#"{{"chain_id": 1, "jobs": {{"noop": {{"interval_s": 5, "gate": "{GATE}"}}}}}}"#))
            .unwrap_err();
        assert!(e.contains("takes only interval_s"), "{e}");
    }

    const PREP_BASE: &str = r#""gate": "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a", "node_url": "http://127.0.0.1:18080",
        "lez_rpc": "http://127.0.0.1:3601", "outbound_host": "/opt/lez/outbound_host", "l1sig": "/opt/lez/l1sig""#;

    fn prep_cfg(extra: &str) -> Result<OperatorConfig, String> {
        OperatorConfig::parse_and_validate(&format!(
            r#"{{"chain_id": 11155111, "jobs": {{"outbound_prep": {{{PREP_BASE}{extra}}}}}}}"#
        ))
    }

    #[test]
    fn outbound_prep_defaults_and_a_full_block() {
        let d = OperatorConfig::default();
        assert_eq!(d.interval_s("outbound_prep"), Some(3_600));
        assert!(d.jobs["outbound_prep"].prep(None).is_none(), "unconfigured until its five settings are given");
        let c = prep_cfg("").unwrap();
        let p = c.jobs["outbound_prep"].prep(None).unwrap();
        assert_eq!(c.interval_s("outbound_prep"), Some(3_600));
        assert_eq!((p.min_hours, p.step_timeout.as_secs(), p.cover, p.elf.clone()), (0.0, 14_400, None, None));
        assert_eq!(p.finality, crate::outbound::gate::Finality::Finalized);
        assert_eq!(p.outbound_host, std::path::PathBuf::from("/opt/lez/outbound_host"));
        let c = prep_cfg(
            r#", "interval_s": 1800, "elf": "/opt/lez/outbound_guest_l1sig.bin", "cover": 24750, "min_hours": 12,
               "step_timeout_s": 7200, "start_slot": 6258000, "eth_finality": {"below_latest": 64}, "autostart": true,
               "genesis": {"tip": 24739, "state": "/opt/lez/state0.bin", "blocks": "/opt/lez/blocks0"},
               "start_msg": {"msg": "0xabababababababababababababababababababababababababababababababab", "slot": 6258563}"#,
        )
        .unwrap();
        let p = c.jobs["outbound_prep"].prep(Some("/w".into())).unwrap();
        assert_eq!((p.cover, p.min_hours, p.step_timeout.as_secs(), p.start_slot), (Some(24_750), 12.0, 7_200, Some(6_258_000)));
        let g = p.genesis.unwrap();
        assert_eq!((g.tip, g.state.display().to_string(), g.blocks.unwrap().display().to_string()), (24_739, "/opt/lez/state0.bin".into(), "/opt/lez/blocks0".into()));
        assert_eq!(p.start_msg.unwrap().1, 6_258_563);
        assert_eq!(p.watch_dir, Some("/w".into()));
        assert_eq!(c.autostart_jobs(), vec!["outbound_prep".to_string()]);
        // saved and loaded back the same
        let again = OperatorConfig::parse_and_validate(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(again, c);
    }

    #[test]
    fn outbound_prep_refusals() {
        for (extra, why) in [
            (r#", "interval_s": 600"#, "at least 900"),
            (r#", "page_hours": 3"#, "does not take page_hours"),
            (r#", "lookback_blocks": 10"#, "does not take page_hours"),
            (r#", "elf": "guest.bin""#, "elf must be an absolute path"),
            (r#", "genesis": {"tip": 1, "state": "state0.bin"}"#, "genesis.state must be an absolute path"),
            (r#", "genesis": {"tip": 1, "state": "/s", "blocks": "b"}"#, "genesis.blocks must be an absolute path"),
            (r#", "genesis": {"tip": 1, "state": "/s", "x": 1}"#, "invalid config"),
            (r#", "min_hours": -1"#, "min_hours"),
            (r#", "step_timeout_s": 10"#, "step_timeout_s"),
            (r#", "step_timeout_s": 100000"#, "step_timeout_s"),
            (r#", "start_msg": {"msg": "0x12", "slot": 1}"#, "start_msg"),
            (r#", "eth_finality": "latest""#, "eth_finality"),
        ] {
            let e = prep_cfg(extra).unwrap_err();
            assert!(e.contains(why), "{extra}: {e}");
        }
        for (block, why) in [
            (r#"{"gate": "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a"}"#, "together"),
            (r#"{"l1sig": "/opt/lez/l1sig"}"#, "together"),
            (r#"{"min_hours": 3}"#, "give gate, node_url, lez_rpc, outbound_host and l1sig"),
            (r#"{"autostart": true}"#, "autostart needs"),
        ] {
            let e = OperatorConfig::parse_and_validate(&format!(r#"{{"chain_id": 1, "jobs": {{"outbound_prep": {block}}}}}"#))
                .unwrap_err();
            assert!(e.contains(why), "{block}: {e}");
        }
        for (was, now, why) in [
            ("http://127.0.0.1:3601", "https://lez:3601", "https"),
            ("http://127.0.0.1:3601", "http://lez:3601/?token=1", "query"),
            ("/opt/lez/outbound_host", "outbound_host", "absolute path"),
            ("/opt/lez/l1sig", "", "absolute path"),
            ("0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a", "0x9a", "20-byte address"),
        ] {
            let base = PREP_BASE.replacen(&format!("\"{was}\""), &format!("\"{now}\""), 1);
            let (k, v) = (was, now);
            let e = OperatorConfig::parse_and_validate(&format!(r#"{{"chain_id": 1, "jobs": {{"outbound_prep": {{{base}}}}}}}"#))
                .unwrap_err();
            assert!(e.contains(why), "{k}={v}: {e}");
        }
        // outbound_prep's settings are refused on the other jobs
        let e = OperatorConfig::parse_and_validate(&format!(
            r#"{{"chain_id": 1, "jobs": {{"outbound_watch": {{"gate": "{GATE}", "node_url": "http://n:1", "lez_rpc": "http://l:1"}}}}}}"#
        ))
        .unwrap_err();
        assert!(e.contains("does not take lez_rpc"), "{e}");
        let e = OperatorConfig::parse_and_validate(r#"{"chain_id": 1, "jobs": {"probe": {"interval_s": 5, "l1sig": "/x"}}}"#)
            .unwrap_err();
        assert!(e.contains("takes only interval_s"), "{e}");
    }

    const RELAY_BASE: &str = r#""listen": "127.0.0.1:3297", "sequencer": "http://127.0.0.1:16760/", "cli": "/opt/lez/lez-bridge",
        "wallet_config": "/w/send/config", "wallet_storage": "/w/send/st", "bridge": "cGfHiC6Kgg3FpFZvgwGcswsCRtp4aBP2fzuXRQPizuN",
        "token_program": "YMN9Qj5jPNp7j14VPcML1B6xGgcPWVZUGLFU3Mnyfaf", "payer": "Public/AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ""#;

    fn relay_cfg(job_extra: &str, relay_extra: &str, pw: bool) -> Result<OperatorConfig, String> {
        let pw = if pw { r#", "password_file": "/w/pw""# } else { "" };
        OperatorConfig::parse_and_validate(&format!(
            r#"{{"chain_id": 1, "jobs": {{"claim_relay": {{"relay": {{{RELAY_BASE}{relay_extra}}}{job_extra}}}}}{pw}}}"#
        ))
    }

    #[test]
    fn claim_relay_defaults_and_a_full_block() {
        let d = OperatorConfig::default();
        assert_eq!(d.interval_s("claim_relay"), Some(15));
        assert!(d.jobs["claim_relay"].relay().is_none(), "unconfigured until relay is given");
        let c = relay_cfg("", "", true).unwrap();
        let j = c.jobs["claim_relay"].relay().unwrap();
        assert_eq!(j.settings, {
            let mut s = crate::relay::core::Settings::new("AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ", "cGfHiC6Kgg3FpFZvgwGcswsCRtp4aBP2fzuXRQPizuN");
            s.desk_only = false;
            s
        }, "relayer.py's defaults, Public/ taken off");
        assert_eq!((j.sequencer.as_str(), j.queue, j.cli_timeout.as_secs(), j.bind_payer), ("http://127.0.0.1:16760", 2, 180, false));
        assert_eq!(j.binding_path(), std::path::PathBuf::from("/w/send/relay-chain.json"));
        let c = relay_cfg(
            r#", "interval_s": 5, "autostart": true"#,
            r#", "max_gas": 300000, "max_fee": 3000000, "min_payer_balance": 0, "daily_max": 10, "ip_daily_max": 2,
               "ip_daily_checks": 20, "max_relays": 2, "max_drops": 4, "retry_after_s": 60, "max_reposts": 1, "burns": false,
               "burn_daily_max": 5, "ip_daily_burns": 1, "max_tx_bytes": 12288, "relay_queue": 0, "cli_timeout_s": 120,
               "busy_retry_s": 10, "drop_confirm_blocks": 2, "repost_after_blocks": 20, "auth_file": "/w/auth",
               "desk_state": "/g/state.json", "network": "/n/lez.json", "dry_run": true, "bind_payer": true"#,
            true,
        )
        .unwrap();
        let j = c.jobs["claim_relay"].relay().unwrap();
        let s = &j.settings;
        assert_eq!((s.max_gas, s.max_fee, s.min_payer_balance, s.daily_max, s.ip_daily_max, s.ip_daily_checks), (300_000, 3_000_000, 0, 10, 2, 20));
        assert_eq!((s.max_relays, s.max_drops, s.retry_after_s, s.max_reposts, s.burns, s.burn_daily_max, s.ip_daily_burns), (2, 4, 60, 1, false, 5, 1));
        assert_eq!((s.max_tx_bytes, s.busy_retry_s, s.drop_confirm_blocks, s.repost_after_blocks, s.dry_run, s.desk_only), (12_288, 10, 2, 20, true, true));
        assert_eq!((j.queue, j.cli_timeout.as_secs(), j.bind_payer), (0, 120, true));
        assert_eq!(c.autostart_jobs(), vec!["claim_relay".to_string()]);
        let again = OperatorConfig::parse_and_validate(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(again, c, "saved and loaded back the same");
    }

    #[test]
    fn claim_relay_refusals() {
        for (job, relay, pw, why) in [
            ("", "", false, "needs the top-level password_file"),
            (r#", "interval_s": 2"#, "", true, "at least 3"),
            (r#", "gate": "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a""#, "", true, "takes interval_s, autostart and relay only"),
            (r#", "l1sig": "/x""#, "", true, "takes interval_s, autostart and relay only"),
            ("", r#", "extra": 1"#, true, "invalid config"),
            ("", r#", "max_gas": 0"#, true, "relay.max_gas must be in"),
            ("", r#", "max_tx_bytes": 100"#, true, "relay.max_tx_bytes"),
            ("", r#", "relay_queue": 99"#, true, "relay.relay_queue"),
            ("", r#", "max_reposts": 11"#, true, "relay.max_reposts"),
            ("", r#", "cli_timeout_s": 1"#, true, "relay.cli_timeout_s"),
            ("", r#", "auth_file": "auth""#, true, "relay.auth_file must be an absolute path"),
            ("", r#", "desk_state": "s.json""#, true, "relay.desk_state must be an absolute path"),
        ] {
            let e = relay_cfg(job, relay, pw).unwrap_err();
            assert!(e.contains(why), "{job} {relay}: {e}");
        }
        for (was, now, why) in [
            ("127.0.0.1:3297", "0.0.0.0:3297", "must be loopback"),
            ("127.0.0.1:3297", "3297", "HOST:PORT"),
            ("http://127.0.0.1:16760/", "http://192.0.2.10:6760", "must be on loopback"),
            ("http://127.0.0.1:16760/", "https://127.0.0.1:1", "https"),
            ("/opt/lez/lez-bridge", "lez-bridge", "relay.cli must be an absolute path"),
            ("/w/send/st", "/st", "folder of its own"),
            ("/w/send/config", "config", "relay.wallet_config must be an absolute path"),
            ("cGfHiC6Kgg3FpFZvgwGcswsCRtp4aBP2fzuXRQPizuN", "0xabc", "relay.bridge must be a base58"),
            ("Public/AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ", "cGfHiC6Kgg3FpFZvgwGcswsCRtp4aBP2fzuXRQPizuN", "an account of its own"),
        ] {
            let base = RELAY_BASE.replacen(&format!("\"{was}\""), &format!("\"{now}\""), 1);
            assert_ne!(base, RELAY_BASE);
            let e = OperatorConfig::parse_and_validate(&format!(
                r#"{{"chain_id": 1, "password_file": "/w/pw", "jobs": {{"claim_relay": {{"relay": {{{base}}}}}}}}}"#
            ))
            .unwrap_err();
            assert!(e.contains(why), "{was}={now}: {e}");
        }
        let e = OperatorConfig::parse_and_validate(r#"{"chain_id": 1, "jobs": {"claim_relay": {"autostart": true}}}"#).unwrap_err();
        assert!(e.contains("autostart needs relay"), "{e}");
        // the other jobs refuse relay
        let e = OperatorConfig::parse_and_validate(&format!(
            r#"{{"chain_id": 1, "jobs": {{"noop": {{"interval_s": 5, "relay": {{{RELAY_BASE}}}}}}}}}"#
        ))
        .unwrap_err();
        assert!(e.contains("does not take relay"), "{e}");
        // an unconfigured claim_relay with only an interval is fine
        assert!(OperatorConfig::parse_and_validate(r#"{"chain_id": 1, "jobs": {"claim_relay": {"interval_s": 30}}}"#).is_ok());
    }
}
