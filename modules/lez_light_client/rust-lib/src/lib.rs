// SPDX-License-Identifier: MIT OR Apache-2.0
//! LEZ light-client core module (RFP-021 Usability #1): the Ethereum light client on LEZ for any
//! Logos app. `lez_light_client.lidl` is the module's contract; the builder generates the trait from it.
//!
//! Every method returns JSON text, `{success, value, error}`; every parameter is a `String`; no
//! method or parameter name is a C++ keyword (the code generator does not escape them).
//!
//! U1 asks for "producing an attestation, verifying one, submitting a consensus-state update, and
//! reading the checkpoint and chain configuration of an instance":
//! - **reading** (`instance`, `head`, `is_recorded`, `follower`): this module, over LEZ JSON-RPC,
//!   no key, nothing sent;
//! - **verifying** (`attest_*` without `confirm`): the module first requires the anchor (the given
//!   execution block hash, or the store's latest) to be one this instance RECORDED (else
//!   `RFP021-E01`, as the program answers), then the operator's `lez-bridge` CLI checks the
//!   statement natively with the program's own code (`--fetch-only`), nothing sent. The job's
//!   `verified` is true only for both;
//! - **producing** (`attest_storage` with `confirm` = "true") and **submitting**
//!   (`submit_update`): the same CLI sends a public transaction signed by a public account of ITS
//!   wallet folder (the CLI wallet path `modules/lez_bridge` uses for developers). Without
//!   `confirm` = "true" both run as a dry run. This module holds no key and reads no wallet file.
//!
//! Why the CLI and not the Names Wallet: an update is an operator's public transaction whose
//! witness (the committee's keys uncompressed, the non-signers' keys) needs BLS12-381 code the CLI
//! has and neither this module nor the Names Wallet has; the bridge relay pays only for bridge
//! claims and burns. A consumer's attestation inside a private transaction belongs to that consumer
//! program's own flow (as the bridge's claim does through `lez_bridge` and the Names Wallet).
//!
//! Ethereum reads (only `head`'s lag) go through the Logos `beacon_api_module` when it answers,
//! else a beacon API (`set_eth_source`).

mod beacon;
mod chain;
mod eth;
mod host;
pub mod job;
mod jobs;
mod lez;
mod send;
mod ssz;
mod wire;

use chain::{LezRpc, SLOTS_PER_PERIOD};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
// Not `Mutex`: the generated scaffold included below imports `std::sync::Mutex` at this level
// itself (E0252 in the module build). Write `std::sync::Mutex` in full here.
use std::sync::Arc;

pub const MODULE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const FEATURES: [&str; 9] = ["read", "is_recorded", "follower", "submit_update", "attest_storage", "attest_account", "attest_log", "follower_job", "build_id"];

/// The instance on the public Logos testnet (LEZ v0.4.1), deployed 2026-12-24 (`docs/lc-testnet-20261224.md`;
/// program and endpoint as in `networks/logos-testnet.json`); a follower keeps it following Sepolia. The
/// earlier default, the bridge demo chain's instance (`https://lez.nameswallet.app/`, program
/// `9Wb7sBxs…NR`, instance `0xe4b7d26a…3600`), is still read with `set_sequencer` and `set_instance`.
pub const DEFAULT_SEQUENCER: &str = "https://testnet.lez.logos.co";
pub const DEFAULT_PROGRAM: &str = "HmzVnCcry6iRVsZKV6EJJJ8GKTmErmSg9d4WgPgvKFS4";
pub const DEFAULT_INSTANCE: &str = "0xf55aff0b2e22008dced7f4b1953fe6fd124f39a63d25005556292f929fc32b25";
pub const DEFAULT_BEACON: &str = "https://lodestar-sepolia.chainsafe.io";


// The scaffold the builder generates from lez_light_client.lidl (the `LezLightClientModule` trait,
// `install`, `RustModuleContext`, the `emit_*` events, the lez_core and beacon_api_module clients),
// its instance lock taken with try_lock (build.rs, scaffold_patch.rs). Unit tests include this
// module's own copy of it (testdata/scaffold/), patched the same way.
// It sits in a module of its own so the lints of this crate do not apply to generated code.
#[allow(clippy::all, clippy::pedantic, unused_imports, unused_mut, unused_variables, dead_code)]
mod scaffold {
    #[cfg(not(test))]
    include!(concat!(env!("OUT_DIR"), "/provider_gen.rs"));
    #[cfg(test)]
    include!(concat!(env!("OUT_DIR"), "/provider_gen_test.rs"));
}
pub use scaffold::*;

pub const SCAFFOLD_LINE: &str = concat!("lez-light-client-scaffold-try-lock=", env!("LEZ_LC_SCAFFOLD_TRY_LOCK_SITES"));
pub const BUILD_COMMIT_LINE: &str = concat!("lez-light-client-build-commit=", env!("LEZ_LC_BUILD_COMMIT"));
pub const BUILD_DATE: &str = env!("LEZ_LC_BUILD_DATE");

#[allow(dead_code)] // used by the generated scaffold only
pub(crate) mod scaffold_busy {
    use serde_json::{json, Value};
    pub const BUSY: &str = "The LEZ Light Client is busy with another call; nothing was done. Ask again in a moment.";
    pub const STOPPED: &str = "The LEZ Light Client module stopped after an internal error; unload it and load it again.";
    pub fn answer(_method: &str) -> Value {
        Value::String(json!({ "success": false, "busy": true, "value": null, "error": BUSY }).to_string())
    }
    pub fn stopped(_method: &str) -> Value {
        Value::String(json!({ "success": false, "value": null, "error": STOPPED }).to_string())
    }
}

fn reply(outcome: Result<Value, String>) -> String {
    match outcome {
        Ok(value) => json!({ "success": true, "value": value, "error": null }),
        Err(error) if error.starts_with(PENDING) => json!({ "success": false, "busy": true, "value": null, "error": error.trim_start_matches(PENDING) }),
        Err(error) => json!({ "success": false, "value": null, "error": error }),
    }
    .to_string()
}

pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LEZ_LC_MODULE_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from).join(".config").join("logos-lez-light-client")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The prefix of an error that means "not done yet, ask again": `reply` turns it into the busy
/// answer every reader of this module already retries (`{success: false, busy: true}`).
const PENDING: &str = "\u{0}pending:";

/// Chain reads never run on the call thread (review finding 4: a slow sequencer must not hold the
/// module's one thread past the host's 20 s call limit). Each read runs on a thread of its own; a
/// call answers from the last result while it is fresh, starts a new read when it is not, and
/// answers busy only when there is no result yet. LEZ reads time out after 6 s (connect 4 s).
#[derive(Default)]
struct Slot {
    result: Option<Result<Value, String>>,
    at_ms: u64,
    reading: bool,
}

/// What a background read needs: a copy of the settings and the chain to read.
#[derive(Clone)]
pub struct Reader {
    settings: Value,
    rpc: Option<Arc<dyn LezRpc + Send + Sync>>,
}

pub struct LightClient {
    pub settings: Value,
    pub dir: PathBuf,
    /// A stand-in chain in tests; `None`: the configured sequencer over HTTP.
    pub rpc: Option<Arc<dyn LezRpc + Send + Sync>>,
    jobs: jobs::Jobs,
    reads: Arc<std::sync::Mutex<HashMap<String, Slot>>>,
    /// Unit tests only: run reads inline instead of on a thread (one test checks the threaded path).
    #[cfg(test)]
    pub sync_reads: bool,
}

impl Default for LightClient {
    fn default() -> Self {
        Self::at(data_dir())
    }
}

impl Reader {
    fn s(&self, k: &str) -> String {
        self.settings[k].as_str().unwrap_or_default().to_owned()
    }

    fn with_rpc<T>(&self, f: impl FnOnce(&dyn LezRpc) -> Result<T, String>) -> Result<T, String> {
        match &self.rpc {
            Some(r) => f(r.as_ref()),
            None => f(&chain::Http(self.s("sequencer"))),
        }
    }

    fn ids(&self) -> Result<([u8; 32], [u8; 32]), String> {
        Ok((chain::account_id(&self.s("program"))?, chain::word(&self.s("instance"))?))
    }

    fn read_config(&self) -> Result<(Vec<u8>, Value), String> {
        let (p, i) = self.ids()?;
        let raw = self.with_rpc(|r| chain::state(r, &chain::config_address(&p, &i), &p))?.ok_or_else(|| format!("no instance {} under program {} on {}", self.s("instance"), self.s("program"), chain::redact(&self.s("sequencer"))))?;
        if chain::instance_id(&p, &raw) != i {
            return Err("the config at this instance's address hashes to another instance id: refusing it".into());
        }
        let c = chain::config_json(&raw)?;
        Ok((raw, c))
    }

    pub fn instance_v(&self) -> Result<Value, String> {
        let (p, i) = self.ids()?;
        let (_, mut c) = self.read_config()?;
        c["program"] = self.s("program").into();
        c["instance"] = chain::hex0x(&i).into();
        c["config_pda"] = chain::b58(&chain::config_address(&p, &i)).into();
        c["store_pda"] = chain::b58(&chain::store_address(&p, &i)).into();
        c["instance_id_checked"] = true.into();
        c["checkpoint_note"] = "Trust enters here: compare the checkpoint with a beacon block root you obtained independently (RFP-021 F9). The Logos Ethereum module has no checkpoint-verification API yet [ext].".into();
        Ok(c)
    }

    /// The verified head from LEZ alone (config and store).
    pub fn head_v(&self) -> Result<Value, String> {
        let (p, i) = self.ids()?;
        let (_, c) = self.read_config()?;
        let raw = self.with_rpc(|r| chain::state(r, &chain::store_address(&p, &i), &p))?.ok_or("the instance has no store")?;
        let mut s = chain::store_json(&raw)?;
        let slot = s["slot"].as_u64().unwrap_or(0);
        let (gt, sps, ws) = (c["genesis_time"].as_u64().unwrap_or(0), c["seconds_per_slot"].as_u64().unwrap_or(12), c["ws_epochs"].as_u64().unwrap_or(1348));
        s["slot_time"] = (gt + slot * sps).into();
        s["ws_deadline"] = (gt + (slot + ws * 32) * sps).into();
        s["ws_expired"] = (now_ms() / 1000 >= gt + (slot + ws * 32) * sps).into();
        s["chain_id"] = c["chain_id"].clone();
        Ok(s)
    }

    pub fn is_recorded_v(&self, value: &str, kind: &str) -> Result<Value, String> {
        let (p, i) = self.ids()?;
        let v = chain::word(value)?;
        let k = match kind.trim() {
            "" | "block_hash" => 1,
            "state_root" => 2,
            other => return Err(format!("kind {other}: block_hash or state_root")),
        };
        let addr = chain::anchor_address(&p, &i, k, &v);
        match self.with_rpc(|r| chain::state(r, &addr, &p))? {
            Some(b) if !b.is_empty() => {
                let rec = chain::anchor_json(&b)?;
                if rec["instance"] != chain::hex0x(&i) || rec["value"] != chain::hex0x(&v) {
                    return Err("the anchor account holds a record for something else".into());
                }
                Ok(json!({"answer": "recorded", "record": rec, "anchor_pda": chain::b58(&addr)}))
            }
            _ => Ok(json!({"answer": "unknown", "anchor_pda": chain::b58(&addr),
                "note": "This instance has not recorded it. It records only the execution blocks of the beacon headers it advanced to, so an Ethereum block can be final without being recorded here; a consumer can use only recorded ones."})),
        }
    }

    /// Ethereum's finality from the beacon API (a background read).
    fn eth_rpc(&self) -> Result<Value, String> {
        let (sig, f) = eth::via_rpc(&self.s("beacon"))?;
        Ok(json!({"finalized_slot": f, "signature_slot": sig, "source": chain::redact(&self.s("beacon"))}))
    }
}

/// The CLI, its first arguments, the wallet folder and its environment (`LightClient::cli`).
type CliRun = (PathBuf, String, String, Vec<(&'static str, String)>);

impl LightClient {
    pub fn at(dir: PathBuf) -> Self {
        let mut settings = json!({
            "sequencer": DEFAULT_SEQUENCER, "program": DEFAULT_PROGRAM, "instance": DEFAULT_INSTANCE,
            "eth_source": "auto", "beacon": DEFAULT_BEACON, "follower": null,
            "cli": {"program": null, "wallet_dir": null, "operator": null, "probe": null},
        });
        if let Some(saved) = std::fs::read_to_string(dir.join("settings.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            if let Some(o) = saved.as_object() {
                for (k, v) in o {
                    settings[k] = v.clone();
                }
            }
        }
        let jobs = jobs::Jobs::new(dir.join("jobs"));
        Self {
            settings,
            dir,
            rpc: None,
            jobs,
            reads: Arc::new(std::sync::Mutex::new(HashMap::new())),
            #[cfg(test)]
            sync_reads: false,
        }
    }

    pub fn reader(&self) -> Reader {
        Reader { settings: self.settings.clone(), rpc: self.rpc.clone() }
    }

    /// A read through the background cache (see [`Slot`]). `key` names what is read and from where.
    fn cached(&self, key: &str, fresh_ms: u64, read: impl FnOnce(Reader) -> Result<Value, String> + Send + 'static) -> Result<Value, String> {
        let key = format!("{key}|{}|{}|{}", self.s("sequencer"), self.s("program"), self.s("instance"));
        #[cfg(test)]
        if self.sync_reads {
            return read(self.reader());
        }
        let now = now_ms();
        let mut map = self.reads.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = map.entry(key.clone()).or_default();
        let fresh = slot.result.is_some() && now.saturating_sub(slot.at_ms) < fresh_ms;
        if !fresh && !slot.reading {
            slot.reading = true;
            let (reads, reader) = (self.reads.clone(), self.reader());
            std::thread::spawn(move || {
                let r = read(reader);
                let mut map = reads.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let slot = map.entry(key).or_default();
                *slot = Slot { result: Some(r), at_ms: now_ms(), reading: false };
            });
        }
        match &slot.result {
            Some(Ok(v)) => {
                let mut v = v.clone();
                if v.is_object() {
                    v["read_age_s"] = (now.saturating_sub(slot.at_ms) / 1000).into();
                    if !fresh {
                        v["read_stale"] = true.into(); // a newer read is under way
                    }
                }
                Ok(v)
            }
            Some(Err(e)) if fresh => Err(e.clone()),
            _ => Err(format!("{PENDING}reading from the chain; ask again in a moment")),
        }
    }

    fn save(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let p = self.dir.join("settings.json");
        std::fs::write(&p, serde_json::to_string_pretty(&self.settings).unwrap()).map_err(|e| format!("{}: {e}", p.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn s(&self, k: &str) -> String {
        self.settings[k].as_str().unwrap_or_default().to_owned()
    }

    fn instance_v(&self) -> Result<Value, String> {
        // the config is write-once on chain: a result stays fresh for 10 minutes
        self.cached("instance", 600_000, |r| r.instance_v())
    }

    fn head_v(&self) -> Result<Value, String> {
        let mut s = self.cached("head", 15_000, |r| r.head_v())?;
        let slot = s["slot"].as_u64().unwrap_or(0);
        let src = self.s("eth_source");
        // Ethereum's finality: through beacon_api_module (an SDK call, kept on the module's thread
        // and bounded at 3 s, never again for 10 min after a failure), else the beacon API in the
        // background.
        let module = if src == "rpc" { None } else { Some(eth::via_logos_module(s["chain_id"].as_u64().unwrap_or(0))) };
        let eth = match module {
            Some(Ok((sig, f))) => Ok(json!({"finalized_slot": f, "signature_slot": sig, "source": "beacon_api_module"})),
            Some(Err(e)) if src == "logos_module" => Err(e),
            other => {
                let why = other.and_then(Result::err);
                self.cached("eth", 30_000, |r| r.eth_rpc()).map(|mut v| {
                    v["logos_module"] = why.map_or(Value::Null, Into::into);
                    v
                })
            }
        };
        s["ethereum"] = match eth {
            Ok(mut e) => {
                let f = e["finalized_slot"].as_u64().unwrap_or(0);
                e["period"] = (e["signature_slot"].as_u64().unwrap_or(0) / SLOTS_PER_PERIOD).into();
                e["lag_slots"] = f.saturating_sub(slot).into();
                e
            }
            // never a missing lag that reads as zero
            Err(e) => json!({"lag_slots": null, "lag_unknown": true, "error": e.trim_start_matches(PENDING)}),
        };
        Ok(s)
    }

    fn is_recorded_v(&self, value: &str, kind: &str) -> Result<Value, String> {
        chain::word(value)?;
        let (v, k) = (value.to_owned(), kind.to_owned());
        self.cached(&format!("anchor:{}:{}", value.trim().to_ascii_lowercase(), kind.trim()), 15_000, move |r| r.is_recorded_v(&v, &k))
    }

    /// The follower's status, judged: `alive` (false when its heartbeat is older than three poll
    /// intervals, at least 3 min, or its pid is gone), `age_s`, and a `verdict` in words. Only an
    /// lc-follower status document is returned, read from a file or from loopback only.
    fn follower_v(&self) -> Result<Value, String> {
        let loc = self.s("follower");
        if loc.is_empty() {
            return Err("no follower set: set_follower(<status.json path> or http://127.0.0.1:<port>/status)".into());
        }
        let text = if let Some(rest) = loc.strip_prefix("http://") {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let host = authority.rsplit_once(':').map_or(authority, |(h, port)| if port.bytes().all(|c| c.is_ascii_digit()) { h } else { authority });
            if authority.contains('@') || !["127.0.0.1", "localhost", "[::1]"].contains(&host) {
                return Err("the follower's status is read on loopback only (http://127.0.0.1:<port>/status, no user info)".into());
            }
            let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(2)).redirects(0).build();
            agent.get(&loc).call().map_err(|e| format!("{}: {}", chain::redact(&loc), match e {
                ureq::Error::Status(c, _) => format!("HTTP {c}"),
                ureq::Error::Transport(t) => t.kind().to_string(),
            }))?.into_string().map_err(|e| e.to_string())?
        } else if loc.contains("://") {
            return Err("set_follower takes a status.json path or a loopback http:// URL".into());
        } else {
            std::fs::read_to_string(&loc).map_err(|e| format!("{loc}: {e}"))?
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("{loc}: {e}"))?;
        let Some(o) = v.as_object() else { return Err(format!("{loc}: not an lc-follower status document")) };
        if !o.get("about").and_then(Value::as_str).is_some_and(|a| a.starts_with("lc-follower status")) {
            return Err(format!("{loc}: not an lc-follower status document"));
        }
        let mut o = o.clone();
        let now = now_ms();
        let beat_ms = o.get("heartbeat_ms").and_then(Value::as_u64).or_else(|| {
            std::path::Path::new(&loc).metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64)
        });
        let poll_s = o.get("fixed").and_then(|f| f["poll_s"].as_u64()).unwrap_or(60);
        let limit_s = (3 * poll_s).max(180);
        let age_s = beat_ms.map(|b| now.saturating_sub(b) / 1000);
        let pid_gone = o.get("fixed").and_then(|f| f["pid"].as_u64()).is_some_and(|p| !std::process::Command::new("kill").args(["-0", &p.to_string()]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success()))
            && !loc.starts_with("http://");
        let stopped = o.get("state").and_then(Value::as_str) == Some("stopped");
        let alive = !stopped && !pid_gone && age_s.is_some_and(|a| a <= limit_s);
        o.insert("age_s".into(), age_s.map_or(Value::Null, Into::into));
        o.insert("alive".into(), alive.into());
        o.insert("verdict".into(), (if stopped { "stopped".to_owned() } else if pid_gone { "not running: its process is gone".to_owned() } else if alive { "running".to_owned() } else { format!("stale: no heartbeat for {} s (limit {limit_s} s); the follower is gone or stuck", age_s.unwrap_or(0)) }).into());
        Ok(Value::Object(o))
    }

    fn cli(&self) -> Result<CliRun, String> {
        let c = &self.settings["cli"];
        let prog = c["program"].as_str().filter(|s| !s.is_empty()).ok_or("no CLI set: set_cli(<lez-bridge>, <wallet folder>, Public/<operator>, <probe>)")?;
        let wallet = c["wallet_dir"].as_str().unwrap_or_default().to_owned();
        let op = c["operator"].as_str().unwrap_or_default().to_owned();
        chain::account_id(&op).map_err(|e| format!("operator: {e}"))?;
        let env = vec![("LEZ_BRIDGE_SEQUENCER", self.s("sequencer")), ("LEE_WALLET_HOME_DIR", wallet), ("TMPDIR", self.dir.join("tmp").display().to_string())];
        Ok((PathBuf::from(prog), op.trim_start_matches("Public/").to_owned(), c["probe"].as_str().unwrap_or_default().to_owned(), env))
    }

    fn submit_v(&mut self, kind: &str, confirm: &str) -> Result<Value, String> {
        let (cli, op, _, env) = self.cli()?;
        let kind = match kind.trim() {
            "finality" | "period" => kind.trim(),
            other => return Err(format!("kind {other}: finality or period")),
        };
        let _ = std::fs::create_dir_all(self.dir.join("tmp"));
        let send = confirm.trim() == "true";
        let mut args: Vec<String> = if send { vec![] } else { vec!["--dry-run".into()] };
        args.extend(["attest", "update-public", "--program", &self.s("program"), "--instance", &self.s("instance"), "--from", &op, "--beacon", &self.s("beacon"), "--kind", kind].map(String::from));
        args.extend(["--committees".into(), self.dir.join("committees").display().to_string()]);
        if kind == "period" {
            args.extend(["--step".into(), "both".into()]);
        }
        let mut j = self.jobs.start(if send { "update" } else { "update-dry" }, &cli, &args, &env)?;
        j["sends"] = send.into();
        Ok(j)
    }

    /// The anchor a statement is checked against: the given execution block hash, or the store's
    /// latest one. Refused with the program's own code unless this instance recorded it, so the
    /// module never reports a statement as verified against a block the instance did not finalize
    /// (RFP-021 F2, U1 "verifying one"). Returns `(hash, record)`.
    fn recorded_anchor(&self, given: Option<&str>) -> Result<(String, Value), String> {
        let hash = match given {
            Some(h) => chain::hex0x(&chain::word(h)?),
            None => self.cached("head", 15_000, |r| r.head_v())?["block_hash"].as_str().unwrap_or_default().to_owned(),
        };
        let r = self.is_recorded_v(&hash, "block_hash")?;
        if r["answer"] != "recorded" {
            return Err(format!("RFP021-E01 header not finalized: execution block {hash} is not an anchor this instance recorded; a statement against it would be refused on chain, so it is not checked here either"));
        }
        Ok((hash, r["record"].clone()))
    }

    fn attest_v(&mut self, request: &str, confirm: &str) -> Result<Value, String> {
        let (cli, op, probe, env) = self.cli()?;
        if probe.is_empty() {
            return Err("no probe consumer set: set_cli(…, <probe program>)".into());
        }
        let r: Value = serde_json::from_str(request).map_err(|e| format!("request_json: {e}"))?;
        let text = |k: &str| r[k].as_str().map(str::to_owned);
        let hexish = |s: &str| s.trim_start_matches("0x").bytes().all(|c| c.is_ascii_hexdigit());
        let mut args: Vec<String> = ["attest", "prove-slot", "--probe", &probe, "--program", &self.s("program"), "--instance", &self.s("instance"), "--from", &op].map(String::from).to_vec();
        let eth = text("eth_rpc").ok_or("eth_rpc: an Ethereum JSON-RPC serving eth_getProof at the anchor")?;
        if !eth.starts_with("https://") && !eth.starts_with("http://") {
            return Err("eth_rpc: an http(s) URL".into());
        }
        args.extend(["--eth-rpc".into(), eth]);
        let contract = text("contract").filter(|c| c.trim_start_matches("0x").len() == 40 && hexish(c)).ok_or("contract: 20 bytes of hex")?;
        args.extend(["--contract".into(), contract]);
        match (text("slot"), r["mapping_slot"].as_u64(), text("key")) {
            (Some(s), None, None) if hexish(&s) => args.extend(["--slot".into(), s]),
            (None, Some(m), Some(k)) if hexish(&k) => args.extend(["--mapping-slot".into(), m.to_string(), "--key".into(), k]),
            _ => return Err("give slot, or mapping_slot (a number) with key".into()),
        }
        match (text("eq"), text("ne")) {
            (Some(v), None) if hexish(&v) => args.extend(["--eq".into(), v]),
            (None, Some(v)) if hexish(&v) => args.extend(["--ne".into(), v]),
            (None, None) => {}
            _ => return Err("one predicate: eq or ne, hex".into()),
        }
        let (anchor, rec) = self.recorded_anchor(text("anchor_block_hash").as_deref())?;
        args.extend(["--anchor-block-hash".into(), anchor.clone()]);
        let send = confirm.trim() == "true";
        if !send {
            args.push("--fetch-only".into());
        }
        let extra = json!({"anchor": anchor, "anchor_recorded": true, "anchor_beacon_slot": rec["beacon_slot"]});
        let mut j = self.jobs.start_with(if send { "attest" } else { "verify" }, &cli, &args, &env, extra)?;
        j["sends"] = send.into();
        Ok(j)
    }
}

impl LightClient {
    fn attest_other(&mut self, what: &str, request: &str, confirm: &str) -> Result<Value, String> {
        let (cli, op, probe, env) = self.cli()?;
        if probe.is_empty() {
            return Err("no probe consumer set: set_cli(…, <probe program>)".into());
        }
        let r: Value = serde_json::from_str(request).map_err(|e| format!("request_json: {e}"))?;
        let eth = r["eth_rpc"].as_str().filter(|u| u.starts_with("https://") || u.starts_with("http://")).ok_or("eth_rpc: an http(s) URL")?.to_owned();
        let mut args: Vec<String> = ["attest", if what == "account" { "prove-account" } else { "prove-log" }, "--probe", &probe, "--program", &self.s("program"), "--instance", &self.s("instance"), "--from", &op, "--eth-rpc", &eth].map(String::from).to_vec();
        if what == "account" {
            let a = r["address"].as_str().filter(|a| a.trim_start_matches("0x").len() == 40 && a.trim_start_matches("0x").bytes().all(|c| c.is_ascii_hexdigit())).ok_or("address: 20 bytes of hex")?;
            let f = r["field"].as_str().filter(|f| ["nonce", "balance", "storage-root", "code-hash"].contains(f)).ok_or("field: nonce, balance, storage-root or code-hash")?;
            args.extend(["--address".into(), a.to_owned(), "--field".into(), f.to_owned()]);
        } else {
            r["anchor_block_hash"].as_str().ok_or("anchor_block_hash: an execution block hash the instance recorded")?;
            let (t, l) = (r["tx_index"].as_u64().ok_or("tx_index: a number")?, r["log_index"].as_u64().ok_or("log_index: a number")?);
            args.extend(["--tx-index".into(), t.to_string(), "--log-index".into(), l.to_string()]);
        }
        let (anchor, rec) = self.recorded_anchor(r["anchor_block_hash"].as_str())?;
        args.extend(["--anchor-block-hash".into(), anchor.clone()]);
        let send = confirm.trim() == "true";
        if !send {
            args.push("--fetch-only".into());
        }
        let extra = json!({"anchor": anchor, "anchor_recorded": true, "anchor_beacon_slot": rec["beacon_slot"]});
        let mut j = self.jobs.start_with(&format!("{}-{what}", if send { "attest" } else { "verify" }), &cli, &args, &env, extra)?;
        j["sends"] = send.into();
        Ok(j)
    }

    fn follower_start_v(&mut self, binary: &str, config: &str, confirm: &str) -> Result<Value, String> {
        if confirm.trim() != "true" {
            return Err("starting the follower sends transactions from its configured wallet: call again with confirm = \"true\"".into());
        }
        let cfg = std::path::Path::new(config.trim());
        if !cfg.is_file() {
            return Err(format!("{}: no such config file", cfg.display()));
        }
        // One follower at a time from this module, also across a module-host restart (the jobs'
        // records hold pid and start time); lc-follower itself also refuses a second process on
        // the same state folder (its lock file).
        let live = self.jobs.live_followers();
        if !live.is_empty() {
            return Err(format!("a follower started by this module is still running ({}): stop it with follower_stop first", live.join(", ")));
        }
        let args = vec!["run".to_owned(), "--config".to_owned(), cfg.display().to_string()];
        let j = self.jobs.start("follower", std::path::Path::new(binary.trim()), &args, &[])?;
        Ok(j)
    }
}

impl LezLightClientModule for LightClient {
    fn config(&mut self) -> String {
        let mut v = self.settings.clone();
        v["module_version"] = MODULE_VERSION.into();
        v["features"] = json!(FEATURES);
        v["build"] = json!({"commit": BUILD_COMMIT_LINE.trim_start_matches("lez-light-client-build-commit="), "built": BUILD_DATE, "version": MODULE_VERSION});
        v["scaffold"] = SCAFFOLD_LINE.into();
        v["data_dir"] = self.dir.display().to_string().into();
        reply(Ok(v))
    }

    fn set_instance(&mut self, program: String, instance: String) -> String {
        reply((|| {
            chain::account_id(&program)?;
            let i = chain::word(&instance)?;
            self.settings["program"] = program.trim().into();
            self.settings["instance"] = chain::hex0x(&i).into();
            self.save()?;
            Ok(json!({"program": self.settings["program"], "instance": self.settings["instance"]}))
        })())
    }

    fn set_sequencer(&mut self, url: String) -> String {
        reply((|| {
            let u = url.trim();
            if !u.starts_with("http://") && !u.starts_with("https://") {
                return Err("an http(s) URL".to_owned());
            }
            self.settings["sequencer"] = u.into();
            self.save()?;
            Ok(json!({"sequencer": u}))
        })())
    }

    fn set_eth_source(&mut self, source: String, beacon_url: String) -> String {
        reply((|| {
            if !["auto", "logos_module", "rpc"].contains(&source.trim()) {
                return Err("auto, logos_module or rpc".to_owned());
            }
            self.settings["eth_source"] = source.trim().into();
            if !beacon_url.trim().is_empty() {
                self.settings["beacon"] = beacon_url.trim().into();
            }
            self.save()?;
            Ok(json!({"eth_source": self.settings["eth_source"], "beacon": self.settings["beacon"]}))
        })())
    }

    fn set_follower(&mut self, status_location: String) -> String {
        reply((|| {
            self.settings["follower"] = status_location.trim().into();
            self.save()?;
            Ok(json!({"follower": self.settings["follower"]}))
        })())
    }

    fn set_cli(&mut self, program: String, wallet_dir: String, operator_account: String, probe: String) -> String {
        let operator = operator_account;
        reply((|| {
            if !operator.trim().is_empty() {
                chain::account_id(&operator)?;
            }
            if !probe.trim().is_empty() {
                chain::account_id(&probe)?;
            }
            self.settings["cli"] = json!({"program": program.trim(), "wallet_dir": wallet_dir.trim(), "operator": operator.trim(), "probe": probe.trim()});
            self.save()?;
            Ok(self.settings["cli"].clone())
        })())
    }

    fn instance(&mut self) -> String {
        reply(self.instance_v())
    }
    fn head(&mut self) -> String {
        reply(self.head_v())
    }
    fn is_recorded(&mut self, value: String, kind: String) -> String {
        reply(self.is_recorded_v(&value, &kind))
    }
    fn follower(&mut self) -> String {
        reply(self.follower_v())
    }
    fn submit_update(&mut self, kind: String, confirm: String) -> String {
        reply(self.submit_v(&kind, &confirm))
    }
    fn attest_storage(&mut self, request_json: String, confirm: String) -> String {
        reply(self.attest_v(&request_json, &confirm))
    }
    fn attest_account(&mut self, request_json: String, confirm: String) -> String {
        reply(self.attest_other("account", &request_json, &confirm))
    }
    fn attest_log(&mut self, request_json: String, confirm: String) -> String {
        reply(self.attest_other("log", &request_json, &confirm))
    }
    fn job(&mut self, id: String) -> String {
        reply(self.jobs.status(id.trim()))
    }
    fn follower_start(&mut self, binary: String, config_path: String, confirm: String) -> String {
        reply(self.follower_start_v(&binary, &config_path, &confirm))
    }
    fn follower_stop(&mut self, id: String) -> String {
        reply(self.jobs.terminate(id.trim()))
    }

    fn lc_configure(&mut self, json: String) -> String {
        reply(job::configure(&json))
    }
    fn lc_start(&mut self) -> String {
        // main.rs's one-follower rule across both paths: not beside an lc-follower started by
        // follower_start (it sends from its own wallet for the same instance, maybe).
        let live = self.jobs.live_followers();
        if !live.is_empty() {
            return reply(Err(format!("an lc-follower started by follower_start is running ({}): follower_stop it first", live.join(", "))));
        }
        reply(job::start())
    }
    fn lc_stop(&mut self) -> String {
        reply(job::stop())
    }
    fn lc_status(&mut self) -> String {
        reply(job::status())
    }
    fn lc_run_once(&mut self) -> String {
        reply(job::run_once())
    }
    fn lc_plan(&mut self) -> String {
        reply(job::plan())
    }

    /// The stop flag, a bounded wait for the job thread (never a join), then Synchronous: the
    /// host fails calls in flight at once, so nothing waits on this module after it answers.
    fn about_to_unload(&mut self) -> logos_rust_sdk::Shutdown {
        job::shutdown();
        logos_rust_sdk::Shutdown::Synchronous
    }
}

/// The builder's loader calls this to hand the module's type to the generated scaffold (as
/// `lez_bridge` does).
#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<LightClient>();
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_scaffold;
#[cfg(test)]
mod tests_job;
#[cfg(test)]
mod tests_send;
#[cfg(test)]
mod tests_vendor;
