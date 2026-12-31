//! The bridge's flows when the person's accounts are in the Names Wallet (`config().wallet ==
//! "names"`): deposit requests from `app_secret` values, claims and burns proposed as private
//! calls, recovery by batch scans. See `wallet.rs` for what this module may hold.
//!
//! Gates, in this order, before anything is proposed (BRIDGE-SDK.md §2, the wallet's refusal
//! rules): access (`request_access`), the bridged tokens accepted as a token source (without it
//! the wallet can't value a change to a token holding and refuses a burn or a second claim),
//! the secret grant for the scope (`app_secret`'s first answer), then the proposal.

use crate::cli;
use crate::config;
use crate::eth;
use crate::privacy;
use crate::store::{self, public_view};
use crate::util::{self, format_amount, hex0x, hex32, now_ms, units};
use crate::wallet::{self, Values};
use crate::Bridge;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A claim's call is built in a few seconds (the material is cached).
const EMIT_PATIENCE: Duration = Duration::from_secs(25);
/// How far past the last found index a recovery scan looks (in values; batches of 64).
const DEFAULT_GAP: u64 = 20;

/// What the CLI's `--emit-call` gave: the call (with the secret in its message: kept in memory
/// only) and the result event (public).
pub struct Emitted {
    pub call: Value,
    pub result: Value,
    pub plan: Value,
}

/// The CLI's NDJSON: the `plan` event, and the `result` or `error` event.
pub fn read_events(out: &str) -> (Value, Option<Value>, Option<Value>) {
    let mut plan = Value::Null;
    let (mut result, mut error) = (None, None);
    for line in out.lines().map(str::trim).filter(|l| l.starts_with('{')) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match v["event"].as_str() {
            Some("plan") => plan = v,
            Some("result") => result = Some(v),
            Some("error") => error = Some(v),
            _ => {}
        }
    }
    (plan, result, error)
}

/// A 32-byte secret held in memory only and volatile-wiped on drop.
///
/// Known tradeoff (same as `relayed.rs`): only this `SecretKey` buffer is overwritten on drop;
/// transient heap copies carrying the secret or `recipient_opening` (the Borsh claim message
/// `Vec<u8>`, hex strings in the built call JSON and `call.to_string()`, and `wallet::app_secret`
/// reply buffers) are freed without wiping. They are in no reply, no log, and no file of this
/// module.
struct SecretKey([u8; 32]);

impl Drop for SecretKey {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

fn claim_refused(r: crate::relayed::Refusal) -> Value {
    json!({ "error": { "code": r.code, "message": r.message, "local_only": true } })
}

struct PreparedNativeClaim {
    dep: crate::config::Deployment,
    bridge: [u8; 32],
    token_program: [u8; 32],
    claimer_str: String,
    claimer: [u8; 32],
    eth_token: [u8; 20],
    denom_index: u32,
    denom: u128,
    cfg: crate::lez::BridgeConfig,
    float: u128,
    source: crate::lez::AttestSource,
    tok: crate::lez::TokenEntry,
    anchor_hash: [u8; 32],
    anchor_hex: String,
    anchor_number: u64,
    mine: eth::DepositEvent,
    path: Vec<[u8; 32]>,
    root: [u8; 32],
    root_hex: String,
    header_rlp: Vec<u8>,
    parsed_proof: crate::attested::ParsedStorageProof,
    eth_reads: u32,
    lez_reads: u32,
}

impl Bridge {
    pub(crate) fn names_mode(&self) -> bool {
        self.cfg.names_wallet()
    }

    fn wstate_path(&self) -> PathBuf {
        self.data.join("wallet.json")
    }

    /// `<data>/wallet.json` (0600): the requests this module made (token source, connect) and
    /// the next exit index per tuple. Nothing secret. Refuses to reset an unreadable file.
    pub(crate) fn wstate(&self) -> Result<Value, String> {
        let mut v = util::read_json_object_strict(&self.wstate_path())?.unwrap_or_else(|| json!({}));
        for k in ["jobs", "exit_next"] {
            if v[k].is_null() {
                v[k] = if k == "jobs" { json!([]) } else { json!({}) };
            }
        }
        Ok(v)
    }

    pub(crate) fn put_wstate(&self, v: &Value) -> Result<(), String> {
        util::ensure_writable_json_object(&self.wstate_path())?;
        util::write_private(&self.wstate_path(), v.to_string().as_bytes()).map_err(|e| format!("cannot save the wallet state: {e}"))
    }

    /// The private accounts the Names Wallet gave this module (bare ids), and whether it is
    /// connected at all.
    pub(crate) fn granted(&self) -> Result<(bool, Vec<Value>), String> {
        self.granted_typed().map_err(|f| f.text())
    }

    /// [`Self::granted`], with why the wallet gave no answer (busy is not "not installed").
    pub(crate) fn granted_typed(&self) -> Result<(bool, Vec<Value>), wallet::Fail> {
        let g = wallet::names_try("granted_accounts", json!([]))?;
        let accounts = g["accounts"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let written = a["account"].as_str().unwrap_or_default();
                json!({ "account": written.trim_start_matches("Private/").trim_start_matches("Public/"), "kind": a["account_kind"], "written": written })
            })
            .collect();
        Ok((g["connected"] == true, accounts))
    }

    fn granted_private(&self) -> Result<Vec<String>, String> {
        Ok(self.granted()?.1.into_iter().filter(|a| a["kind"] == "private").filter_map(|a| a["account"].as_str().map(str::to_owned)).collect())
    }

    /// The private account to use: `asked` if the wallet gave it, else the first it gave.
    fn names_account(&self, asked: &str) -> Result<String, String> {
        let mine = self.granted_private()?;
        let a = asked.trim().trim_start_matches("Private/").trim_start_matches("Public/");
        if a.is_empty() {
            return mine.into_iter().next().ok_or_else(|| "the Names Wallet hasn't given this app a private account yet: connect it (Settings) and pick a private account".to_owned());
        }
        if mine.iter().any(|m| m == a) {
            Ok(a.to_owned())
        } else {
            Err(format!("Private/{a} isn't one of the private accounts the Names Wallet gave this app; connect it again and pick it"))
        }
    }

    /// Raw (non-`Patient`) LEZ JSON-RPC reader for deployment `d`, used by the background block
    /// worker so HTTP 429 (`rate_limited`) pauses all new starts in its scheduler directly.
    fn lez_raw_rpc(&self, d: &config::Deployment) -> Result<std::sync::Arc<dyn crate::lez::LezRpc + Send + Sync>, String> {
        if let Some(r) = &self.relayed.rpc_override {
            return Ok(r.clone());
        }
        if d.lez_rpc.is_empty() {
            return Err(format!("the deployment \"{}\" has no Logos RPC endpoint configured; choose a deployment with one in Settings", d.name));
        }
        Ok(std::sync::Arc::new(crate::lez::Http::new(&d.lez_rpc)))
    }

    /// A LEZ JSON-RPC reader for deployment `d` (used by native reads/checks; requires no claim relay).
    fn lez_read_rpc(&self, d: &config::Deployment) -> Result<std::sync::Arc<dyn crate::lez::LezRpc + Send + Sync>, String> {
        Ok(std::sync::Arc::new(crate::lez::Patient::new(self.lez_raw_rpc(d)?)))
    }

    fn lez_block_budget_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(b) = self.relayed.lez_blocks.budget_override_ms {
            return b;
        }
        crate::lez_blocks::DEFAULT_BUDGET_MS
    }

    /// Status of this deployment's LEZ bridge-blocks cache (`lez_blocks_status()`).
    pub(crate) fn lez_blocks_status_now(&self) -> Result<Value, String> {
        let d = self.deployment().clone();
        let genesis = crate::lez_blocks::genesis_block(&d);
        let raw_rpc = match self.lez_raw_rpc(&d) {
            Ok(r) => r,
            Err(e) => {
                let st = crate::lez_blocks::BlockCacheStatus {
                    state: "error",
                    progress: crate::lez_blocks::BlockScanProgress::new(genesis, genesis, genesis.saturating_sub(1)),
                    error: Some(e),
                };
                return Ok(st.to_json());
            }
        };
        let patient_rpc = std::sync::Arc::new(crate::lez::Patient::new(raw_rpc.clone()));
        let st = crate::lez_blocks::status(patient_rpc.as_ref(), raw_rpc, &self.data, &d)?;
        Ok(st.to_json())
    }

    fn sync_lez_blocks(&mut self, d: &config::Deployment) -> Result<crate::lez_blocks::SyncOutcome, String> {
        let raw_rpc = self.lez_raw_rpc(d)?;
        let patient_rpc = std::sync::Arc::new(crate::lez::Patient::new(raw_rpc.clone()));
        let budget = self.lez_block_budget_ms();
        let mut state = std::mem::take(&mut self.relayed.lez_blocks);
        let out = crate::lez_blocks::sync_foreground(patient_rpc.as_ref(), raw_rpc, &self.data, d, budget, &mut state);
        self.relayed.lez_blocks = state;
        out.map_err(|p| p.message)
    }

    /// Pre-checks a private burn against the on-chain bridge Config before anything is proposed.
    fn check_burn_config(cfg: &crate::lez::BridgeConfig, definition: &[u8; 32], symbol: &str, amount: u128) -> Result<(), String> {
        if cfg.burn_frozen {
            return Err("Burning is frozen on this bridge: redemptions are paused right now; nothing was proposed.".to_owned());
        }
        let tok = cfg
            .tokens
            .iter()
            .find(|t| t.definition == *definition && t.registered)
            .ok_or_else(|| format!("{symbol} is not registered on this bridge; nothing was proposed."))?;
        if tok.burn_frozen {
            return Err(format!("Burning is frozen for {symbol}: redemptions of this token are paused right now; nothing was proposed."));
        }
        if !tok.denoms.contains(&amount) {
            return Err(format!("That amount ({amount} base units) is not one of {symbol}'s registered denominations on this bridge; nothing was proposed."));
        }
        Ok(())
    }

    /// The bridge config (`show --json`), for the token source's decimals: read natively from the
    /// deployment's LEZ endpoint first (as `registry_now` does), and fall back to the developer
    /// CLI only when the deployment has no LEZ RPC configured.
    fn show_json(&self) -> Result<Value, String> {
        let d = self.deployment();
        if !d.lez_rpc.is_empty() || self.relayed.rpc_override.is_some() {
            let rpc = self.lez_read_rpc(d)?;
            let bridge = crate::util::lez_account(&d.bridge_program)?;
            return crate::lez::show_json(rpc.as_ref(), &bridge);
        }
        if let Ok(c) = self.wallet_cli() {
            if !c.json_mode() {
                return Err("this needs a lez-bridge CLI that speaks --json (CLI-CONTRACT.md)".to_owned());
            }
            return c.show(&d.bridge_program);
        }
        Err(format!("the deployment \"{}\" has no Logos RPC endpoint configured; choose a deployment with one in Settings", d.name))
    }

    /// Whether the bridged tokens are a token source the person accepted; proposes them once
    /// (first run) when not. Returns `(accepted, the request to watch)`.
    pub(crate) fn token_source(&self, propose: bool) -> Result<(bool, Value), String> {
        let tp = self.deployment().token_program.clone();
        let sources = wallet::names("token_sources", json!([]))?;
        if sources.as_array().is_some_and(|l| l.iter().any(|s| s["token_program"] == tp.as_str())) {
            return Ok((true, Value::Null));
        }
        let mut st = self.wstate()?;
        // Only a request for this bridge's tokens: an earlier bridge's yes says nothing about them.
        if let Some(id) = st["token_source_request"].as_str().filter(|_| st["token_source_program"] == tp.as_str()) {
            if let Ok(r) = wallet::names("request_status", json!([id])) {
                if matches!(r["state"].as_str(), Some("pending")) {
                    return Ok((false, r));
                }
                if matches!(r["state"].as_str(), Some("approved") | Some("done")) {
                    return Ok((true, Value::Null));
                }
            }
        }
        if !propose {
            return Ok((false, Value::Null));
        }
        let defs = wallet::token_definitions(&self.show_json()?, self.deployment())?;
        let r = wallet::names("propose_token_source", json!([tp, defs.to_string()]))?;
        st["token_source_request"] = r["request"].clone();
        st["token_source_program"] = Value::from(tp.as_str());
        self.put_wstate(&st)?;
        Ok((false, r))
    }

    /// The gates before a proposal: access, then (for claims and burns) the token source.
    /// `Some(needs)` when the person has something to approve first.
    fn wallet_gate(&self, token_source: bool) -> Result<Option<Value>, String> {
        let (connected, accounts) = self.granted()?;
        if !connected {
            let r = wallet::names("request_access", json!([wallet::ACCESS_REASON]))?;
            return Ok(Some(wallet::needs("connect", &r, "Connect your Names Wallet: approve this app in the Names app and give it a private account.")?));
        }
        if !accounts.iter().any(|a| a["kind"] == "private") {
            // The wallet can't add an account to an existing access: nothing to approve, so an error.
            return Err("Your Names Wallet gave this app no private account. In the Names app, take this app's access back (Settings, Connected apps) and connect again with a private account. Nothing was sent.".to_owned());
        }
        if token_source {
            let (ok, req) = self.token_source(true)?;
            if !ok {
                return Ok(Some(wallet::needs(
                    "token_source",
                    &req,
                    "Approve the bridged tokens in the Names app first: your wallet needs to know them to show and check what a claim or a burn changes.",
                )?));
            }
        }
        Ok(None)
    }

    fn secret_needs(req: &Value, scope: &str) -> Result<Value, String> {
        wallet::needs(
            "secret",
            req,
            &format!("Approve \"{scope}\" in the Names app: your wallet makes this app's deposit and exit secrets from your account, so they come back when you restore the wallet from its recovery phrase."),
        )
    }

    /// The claim secret of a stored deposit: its own (imported, or made in CLI mode) or the
    /// wallet's value for its index.
    fn deposit_secret(&self, d: &Value) -> Result<Result<[u8; 32], Value>, String> {
        if let Some(s) = d["secret"].as_str() {
            return Ok(Ok(hex32(s)?));
        }
        let index = d["key_index"].as_u64().ok_or("this deposit has neither a secret nor a wallet index")?;
        let (cfg, token, denom) = (hex32(&self.deployment().cfg_id)?, util::eth_address(d["eth_token"].as_str().unwrap_or_default())?, units(d["denom"].as_str().unwrap_or("0"))?);
        let account = d["account"].as_str().unwrap_or_default();
        match wallet::app_secret(account, wallet::SCOPE_DEPOSIT, &wallet::deposit_context(&cfg, &token, denom), wallet::TAG_DEPOSIT, index, 1)? {
            Values::Pending(req) => Ok(Err(Self::secret_needs(&req, wallet::SCOPE_DEPOSIT)?)),
            Values::Granted(v) => {
                let k = v[0];
                let c = wallet::deposit_commitment(&k, &util::lez_account(account)?, &token, denom, &cfg);
                if !hex0x(&c).eq_ignore_ascii_case(d["commitment"].as_str().unwrap_or_default()) {
                    return Err("the Names Wallet gives another secret for this deposit than the one it was made with (another account or another wallet?); nothing was proposed".to_owned());
                }
                Ok(Ok(k))
            }
        }
    }

    /// Runs `args` with the secret on stdin (never on argv, never in a file) and `--emit-call` to a
    /// new file in a folder of its own; reads the call and removes that folder whatever happens.
    pub(crate) fn emit(&self, mut args: Vec<String>, secret: Option<&[u8; 32]>, patience: Duration) -> Result<Result<Emitted, Value>, String> {
        let c = self.wallet_cli()?;
        if !c.json_mode() {
            return Err("the Names Wallet path needs a lez-bridge CLI that speaks --json and --emit-call (CLI-CONTRACT.md)".to_owned());
        }
        let dir = cli::call_dir(&c.tmp_dir)?;
        let call_path = dir.join("call");
        let input = secret.map(|k| hex0x(k));
        if input.is_some() {
            args.extend(["--secret-file".to_owned(), "-".to_owned()]);
        }
        args.extend(["--emit-call".to_owned(), call_path.display().to_string()]);
        let mut a = vec!["--json".to_owned()];
        a.extend(args);
        let ran = cli::run_input(c.command(&a), input.as_ref().map(String::as_bytes), patience);
        let call = std::fs::read_to_string(&call_path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
        let _ = std::fs::remove_dir_all(&dir);
        let (code, out) = ran?;
        let (plan, result, error) = read_events(&out);
        if let Some(e) = error {
            return Ok(Err(json!({ "code": e["code"], "message": e["message"], "local_only": e["local_only"] })));
        }
        match (code, result, call) {
            (Some(0), Some(result), Some(call)) => Ok(Ok(Emitted { call, result, plan })),
            _ => Err(cli::cli_failure(&out)),
        }
    }

    fn emit_cli_claim_call(
        &self,
        d: &Value,
        k: &[u8; 32],
        leaves: &std::path::Path,
        dir: &std::path::Path,
        anchor: &str,
        index: u64,
        reveal: bool,
    ) -> Result<Result<Emitted, Value>, String> {
        let dep = self.deployment().clone();
        let mut a: Vec<String> = [
            "claim-attested", "--bridge", &dep.bridge_program, "--token-program", &dep.token_program, "--from", d["account"].as_str().unwrap_or_default(),
            "--eth-token", d["eth_token"].as_str().unwrap_or_default(), "--denom-index", &d["denom_index"].to_string(), "--denom",
            d["denom"].as_str().unwrap_or_default(), "--cfg-id", &dep.cfg_id, "--leaves", &leaves.display().to_string(), "--index", &index.to_string(),
            "--proof", &dir.join("eth_getProof.json").display().to_string(), "--anchor-block-hash", anchor, "--header-rlp",
            &dir.join("header.rlp.hex").display().to_string(),
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        if reveal {
            a.push("--reveal-recipient".into());
        }
        match self.emit(a, Some(k), EMIT_PATIENCE)? {
            Ok(e) => Ok(Ok(e)),
            Err(error) => Ok(Err(json!({ "error": error }))),
        }
    }

    /// The claim of a stored deposit as a private call (built natively when no CLI is set, or via the
    /// CLI when configured; nothing proposed).
    fn names_claim_call(&mut self, d: &Value, reveal: bool) -> Result<Result<Emitted, Value>, String> {
        if let Some(n) = self.wallet_gate(true)? {
            return Ok(Err(n));
        }
        let k = match self.deposit_secret(d)? {
            Ok(k) => SecretKey(k),
            Err(n) => return Ok(Err(n)),
        };
        if self.cfg.cli.is_none() {
            return self.names_claim_call_native(d, &k.0, reveal);
        }
        let (leaves, dir, anchor, index) = match self.claim_material(d)? {
            crate::ClaimMaterial::Ready { leaves, dir, anchor, leaf_index, .. } => (leaves, dir, anchor, leaf_index),
            crate::ClaimMaterial::Reading(progress) => {
                return Ok(Err(json!({
                    "reading": progress.to_json(),
                    "message": progress.message(),
                })));
            }
        };
        self.emit_cli_claim_call(d, &k.0, &leaves, &dir, &anchor, index, reveal)
    }

    /// Native attested (v8 / RFP-021) private claim call builder for stock installs with no CLI.
    /// Checks on-chain bridge config, freezes, nullifier, recorded light-client anchor, deposit
    /// commitment, Merkle root, header RLP, storage proof, and float, then builds the exact
    /// `propose_private_call` JSON without spawning any external binary or writing `k` to disk.
    pub(crate) fn names_claim_call_native(&mut self, d: &Value, k: &[u8; 32], reveal: bool) -> Result<Result<Emitted, Value>, String> {
        let prepared = match self.prepare_native_claim_material(d, Some(k))? {
            Ok(p) => p,
            Err(v) => return Ok(Err(v)),
        };
        self.finish_native_claim_call(prepared, k, reveal, false)
    }

    /// Stage 1 of native attested claim: checks on-chain bridge config, freezes, known nullifier,
    /// recorded light-client anchor, deposit inclusion under anchor, Merkle root, header RLP, and
    /// storage proof WITHOUT asking the Names Wallet for any secret.
    fn prepare_native_claim_material(&mut self, d: &Value, k_opt: Option<&[u8; 32]>) -> Result<Result<PreparedNativeClaim, Value>, String> {
        let cur = self.deployment().clone();
        let dep = match self.deposit_deployment(d) {
            Ok(dep) => dep,
            Err(e) => {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: "unknown_deployment",
                    message: e,
                })));
            }
        };
        if dep.name != cur.name || dep.vault != cur.vault || dep.chain_id != cur.chain_id {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: "cfg_mismatch",
                message: format!(
                    "This deposit belongs to {}, not the current deployment {}. Switch deployments before claiming. Nothing was proposed.",
                    crate::config::plain_label(&dep.name),
                    crate::config::plain_label(&cur.name),
                ),
            })));
        }
        if dep.attest_program.is_empty() {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: "cfg_mismatch",
                message: "This bridge deployment has no Ethereum light client configured for attested private claims.".to_owned(),
            })));
        }
        let bridge = util::lez_account(&dep.bridge_program)?;
        let token_program = util::lez_account(&dep.token_program)?;
        let claimer_str = d["account"].as_str().unwrap_or_default().trim().trim_start_matches("Private/").trim_start_matches("Public/").to_owned();
        let claimer = util::lez_account(&claimer_str)?;
        let eth_token = util::eth_address(d["eth_token"].as_str().unwrap_or_default())?;
        let denom_index = u32::try_from(d["denom_index"].as_u64().ok_or("this deposit has no denomination index")?)
            .map_err(|_| "denomination index out of range".to_owned())?;
        let denom = units(d["denom"].as_str().unwrap_or_default())?;
        let stored_commitment = hex32(d["commitment"].as_str().unwrap_or_default())?;

        let mut lez_reads = 0u32;
        let mut eth_reads = 0u32;

        // 1. Read bridge Config and native float on LEZ.
        let rpc = self.lez_read_rpc_for(&dep)?;
        lez_reads += 1;
        let is_lez_outage_str = |e: &str| -> bool {
            let s = e.to_ascii_lowercase();
            [
                "could not reach",
                "timed out",
                "answered http 5",
                "answered http 429",
                "slow down",
                "endpoint is busy",
                "relay is busy",
                "relay is not answering",
                "isn't json",
                "failed to read",
            ]
            .iter()
            .any(|k| s.contains(k))
        };
        let private_wait_refusal = || {
            claim_refused(crate::relayed::Refusal {
                code: "unreachable",
                message: "Logos is not answering right now; wait and try again shortly. Nothing was proposed and your deposit stays claimable.".to_owned(),
            })
        };
        let Some((cfg, float)) = (match crate::lez::bridge_config_with_float(rpc.as_ref(), &bridge) {
            Ok(v) => v,
            Err(e) if is_lez_outage_str(&e) => return Ok(Err(private_wait_refusal())),
            Err(e) => return Err(e),
        }) else {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: "no_bridge",
                message: format!("There is no bridge {} on {} (the network may have been reset).", dep.bridge_program, dep.network),
            })));
        };
        let source = match crate::attested::validate_attested_config(&cfg, &dep) {
            Ok(s) => s,
            Err(r) => return Ok(Err(claim_refused(r))),
        };
        lez_reads += 1;
        match crate::lez::chain_channel_id(rpc.as_ref()) {
            Ok(Some(ch)) if ch == cfg.lez_chain_id => {}
            Ok(_) => {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: "wrong_chain",
                    message: format!(
                        "The bridge on {} was initialised for another Logos chain than the one this app reaches: a copy, not the deployment. Nothing was proposed.",
                        dep.network
                    ),
                })));
            }
            Err(e) if is_lez_outage_str(&e) => return Ok(Err(private_wait_refusal())),
            Err(e) => {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: "bridge_unreadable",
                    message: format!("This module can't read the chain's identity: {e}"),
                })));
            }
        }
        let tok = match crate::attested::check_token_and_freezes(&cfg, &eth_token, denom_index, denom) {
            Ok(t) => t,
            Err(r) => return Ok(Err(claim_refused(r))),
        };
        if let Err(r) = crate::attested::check_token_definition(&tok, &dep) {
            return Ok(Err(claim_refused(r)));
        }

        // 2. Already claimed? Only from what this computer knows: a server asked about the claim
        // number now could tie this deposit to the claim that uses it later. The one direct check
        // comes last, just before the claim goes to the wallet (`finish_native_claim_call`).
        if self.claimed_in_kept_blocks(d, &dep).is_some() || (d["claimed"] == true && self.local_claim_confirmed(d)) {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: "already_claimed",
                message: "This deposit was claimed already: its claim nullifier is spent. Nothing was proposed.".to_owned(),
            })));
        }

        // 3. Read RFP-021 light client head & verify the anchor is recorded on LEZ.
        let head = match crate::lez::read_light_client_counted_detailed(rpc.as_ref(), &dep, &mut lez_reads) {
            Ok(h) => h,
            Err(e) if e.transient => return Ok(Err(private_wait_refusal())),
            Err(e) => {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: "anchor_not_finalized",
                    message: e.plain,
                })));
            }
        };
        if !head.anchor_recorded {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: "anchor_not_finalized",
                message: "The light client's latest anchor is not recorded on Logos yet; try again after the next update.".to_owned(),
            })));
        }
        let anchor_hash = head.anchor_block_hash;
        let anchor_hex = hex0x(&anchor_hash);

        // Resolve the anchor block number from the verified header RLP (and cache the verified
        // header RLP so fetch_material_native reuses it without a second RPC call).
        let cached_rlp = self
            .relayed
            .header_rlp_cache
            .lock()
            .ok()
            .and_then(|c| c.get(&(dep.chain_id, anchor_hash)).cloned())
            .filter(|rlp| crate::attested::check_header_rlp_bytes(rlp, &anchor_hash).is_ok());
        let verified_rlp = match cached_rlp {
            Some(rlp) => rlp,
            None => {
                let eth = self.eth_for(dep.chain_id)?;
                eth_reads += 1;
                let hdr_json = match eth.block_json_by_hash(&anchor_hex)? {
                    Some(h) => h,
                    None => {
                        return Ok(Err(claim_refused(crate::relayed::Refusal {
                            code: "anchor_not_finalized",
                            message: "the anchor's Ethereum block is unknown (the Ethereum RPC did not find it)".to_owned(),
                        })));
                    }
                };
                let rlp = match crate::attested::verified_header_rlp_object(&hdr_json, &anchor_hash) {
                    Ok(r) => r,
                    Err(r) => return Ok(Err(claim_refused(r))),
                };
                if let Ok(mut cache) = self.relayed.header_rlp_cache.lock() {
                    cache.insert((dep.chain_id, anchor_hash), rlp.clone());
                }
                rlp
            }
        };
        let anchor_number = match crate::attested::block_number_from_header_rlp(&verified_rlp) {
            Ok(n) => n,
            Err(r) => return Ok(Err(claim_refused(r))),
        };
        if let Some(lc_num) = head.anchor_block_number {
            if lc_num != anchor_number {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: "proof_invalid",
                    message: format!(
                        "the light client's anchor block number ({lc_num}) disagrees with the verified Ethereum block header ({anchor_number})"
                    ),
                })));
            }
        }

        // 4. Read vault Deposit logs, verify deposit <= anchor block, commitment, and Merkle root.
        // If a saved vault-logs cache fails the leaves/root check (or misses our commitment),
        // delete the cache file and read the logs again once, as `fetch_material_native` does.
        let cache_path = eth::vault_cache_path(&self.data, dep.chain_id, &dep.vault);
        let (mine, leaves, path, root) = {
            let mut attempt = 0u8;
            loop {
                let had_cache = cache_path.exists();
                let events = match self.read_events_for(&dep, self.log_budget())? {
                    crate::VaultEvents::Done { events, .. } => events,
                    crate::VaultEvents::Reading { progress, .. } => {
                        return Ok(Err(json!({
                            "reading": progress.to_json(),
                            "message": progress.message(),
                        })));
                    }
                };
                let under: Vec<eth::DepositEvent> = events.iter().filter(|e| e.block <= anchor_number).cloned().collect();
                let Some(mine) = under.iter().find(|e| e.commitment == stored_commitment).cloned() else {
                    if !events.iter().any(|e| e.commitment == stored_commitment) && attempt == 0 && had_cache {
                        let _ = std::fs::remove_file(&cache_path);
                        self.relayed.log_reader.tail_by_vault.remove(&(dep.chain_id, dep.vault));
                        self.relayed.log_cache = None;
                        attempt += 1;
                        continue;
                    }
                    return Ok(Err(claim_refused(if events.iter().any(|e| e.commitment == stored_commitment) {
                        crate::relayed::Refusal {
                            code: "anchor_not_finalized",
                            message: "insufficient finality: this deposit is newer than the attestation's latest anchor; it becomes claimable after the next attestation update".to_owned(),
                        }
                    } else {
                        crate::relayed::Refusal {
                            code: "not_in_vault",
                            message: "this deposit has not been seen in the vault yet".to_owned(),
                        }
                    })));
                };
                if mine.token != eth_token || mine.denom_index != denom_index {
                    return Ok(Err(claim_refused(crate::relayed::Refusal {
                        code: "wrong_leaf",
                        message: "This deposit's token or denomination does not match what the vault recorded.".to_owned(),
                    })));
                }
                if let Some(k) = k_opt {
                    if let Err(r) = crate::attested::check_commitment(k, &claimer, &eth_token, denom, &cfg.cfg_id, &mine.commitment) {
                        return Ok(Err(claim_refused(r)));
                    }
                }

                let mut leaves = Vec::with_capacity(under.len());
                let mut mismatch: Option<crate::relayed::Refusal> = None;
                for (i, ev) in under.iter().enumerate() {
                    if ev.leaf_index != i as u64 {
                        mismatch = Some(crate::relayed::Refusal {
                            code: "leaves_mismatch",
                            message: format!("the vault's deposit logs are missing leaf {i}; try another Ethereum RPC in Settings"),
                        });
                        break;
                    }
                    let Some(ev_tok) = cfg.tokens.iter().find(|t| t.eth_token == ev.token) else {
                        mismatch = Some(crate::relayed::Refusal {
                            code: "leaves_mismatch",
                            message: format!("the vault holds a deposit of {} at leaf {}, a token the bridge doesn't list", eth::addr_hex(&ev.token), ev.leaf_index),
                        });
                        break;
                    };
                    let Some(&ev_denom) = ev_tok.denoms.get(ev.denom_index as usize) else {
                        mismatch = Some(crate::relayed::Refusal {
                            code: "leaves_mismatch",
                            message: format!("leaf {} names a denomination the bridge doesn't have", ev.leaf_index),
                        });
                        break;
                    };
                    leaves.push(store::deposit_leaf(&cfg.cfg_id, &ev.token, ev_denom, &ev.commitment));
                }
                if let Some(refusal) = mismatch {
                    let _ = std::fs::remove_file(&cache_path);
                    self.relayed.log_reader.tail_by_vault.remove(&(dep.chain_id, dep.vault));
                    self.relayed.log_cache = None;
                    if attempt == 0 {
                        attempt += 1;
                        continue;
                    }
                    return Ok(Err(claim_refused(refusal)));
                }
                let idx = mine.leaf_index as usize;
                let path = crate::relayed::merkle_path(&leaves, idx);
                let root = crate::relayed::merkle_root(&leaves[idx], mine.leaf_index, &path);
                if root != under.last().unwrap().root {
                    let _ = std::fs::remove_file(&cache_path);
                    self.relayed.log_reader.tail_by_vault.remove(&(dep.chain_id, dep.vault));
                    self.relayed.log_cache = None;
                    if attempt == 0 {
                        attempt += 1;
                        continue;
                    }
                    return Ok(Err(claim_refused(crate::relayed::Refusal {
                        code: "leaves_mismatch",
                        message: "the vault's tree as rebuilt here does not give the vault's own root at the anchor block; try another Ethereum RPC in Settings".to_owned(),
                    })));
                }
                break (mine, leaves, path, root);
            }
        };
        let root_hex = hex0x(&root);

        // 5. Fetch (or reuse cached) header RLP and storage proof on disk, using config's deposit_root_slot.
        let mdir = self.data.join("material");
        util::private_dir(&mdir).map_err(|e| e.to_string())?;
        let leaves_text: String = leaves.iter().map(|l| format!("{}\n", hex0x(l))).collect();
        util::write_private(&mdir.join(format!("leaves-{}.txt", &root_hex[2..14])), leaves_text.as_bytes()).map_err(|e| e.to_string())?;
        let dir = mdir.join(format!("{}-{}", &anchor_hex[2..14], &root_hex[2..14]));
        match self.fetch_material_native(&dep, &root_hex, &anchor_hex, anchor_number, source.deposit_root_slot, &dir) {
            Ok(reads) => eth_reads += reads,
            Err(crate::FetchMaterialError::ProofInvalid(message)) => {
                return Ok(Err(claim_refused(crate::relayed::Refusal { code: "proof_invalid", message })));
            }
            Err(crate::FetchMaterialError::Other(e)) => return Err(e),
        }

        let header_rlp = util::hex_bytes(
            std::fs::read_to_string(dir.join("header.rlp.hex"))
                .map_err(|e| format!("cannot read header.rlp.hex: {e}"))?
                .trim(),
        )?;
        if let Err(r) = crate::attested::check_header_rlp_bytes(&header_rlp, &anchor_hash) {
            return Ok(Err(claim_refused(r)));
        }
        let disk_number = match crate::attested::block_number_from_header_rlp(&header_rlp) {
            Ok(n) => n,
            Err(r) => return Ok(Err(claim_refused(r))),
        };
        if disk_number != anchor_number {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: "proof_invalid",
                message: format!(
                    "the saved Ethereum block header's number ({disk_number}) disagrees with the verified anchor block ({anchor_number})"
                ),
            })));
        }
        let state_root = match crate::attested::state_root_from_header_rlp(&header_rlp) {
            Ok(sr) => sr,
            Err(r) => return Ok(Err(claim_refused(r))),
        };
        let slot = crate::attested::deposit_root_slot_key(&root, source.deposit_root_slot);
        let proof_json = util::read_json(&dir.join("eth_getProof.json")).ok_or("saved eth_getProof.json is not valid JSON")?;
        let proof_rpc = self.cfg.proof_rpc_for(dep.chain_id).unwrap_or("the configured proof RPC");
        let parsed_proof = match crate::attested::parse_and_check_storage_proof(&proof_json, &cfg.vault, &slot) {
            Ok(p) => p,
            Err(r) => {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: r.code,
                    message: crate::attested::proof_mismatch_message(proof_rpc, &r.message),
                })));
            }
        };
        if let Err(r) = crate::attested::verify_proof_trie(&state_root, &cfg.vault, &slot, &parsed_proof) {
            return Ok(Err(claim_refused(crate::relayed::Refusal {
                code: r.code,
                message: crate::attested::proof_mismatch_message(proof_rpc, &r.message),
            })));
        }

        Ok(Ok(PreparedNativeClaim {
            dep,
            bridge,
            token_program,
            claimer_str,
            claimer,
            eth_token,
            denom_index,
            denom,
            cfg,
            float,
            source,
            tok,
            anchor_hash,
            anchor_hex,
            anchor_number,
            mine,
            path,
            root,
            root_hex,
            header_rlp,
            parsed_proof,
            eth_reads,
            lez_reads,
        }))
    }

    /// Stage 2 of native attested claim: once the privacy delay gate has passed and `k` is
    /// available, verifies commitment & nullifier (if not already checked) and builds the call.
    fn finish_native_claim_call(&self, mut p: PreparedNativeClaim, k: &[u8; 32], reveal: bool, sending: bool) -> Result<Result<Emitted, Value>, String> {
        if let Err(r) = crate::attested::check_commitment(k, &p.claimer, &p.eth_token, p.denom, &p.cfg.cfg_id, &p.mine.commitment) {
            return Ok(Err(claim_refused(r)));
        }
        if sending {
            let rpc = self.lez_read_rpc_for(&p.dep)?;
            let nf = crate::attested::nullifier(k, &p.claimer, &p.eth_token, p.denom);
            p.lez_reads += 1;
            let nf_used = match crate::lez::bridge_pda_used(rpc.as_ref(), &p.bridge, &crate::lez::nullifier_seed(&nf)) {
                Ok(used) => used,
                Err(prob) if crate::retry::is_lez_outage(&prob) => {
                    return Ok(Err(claim_refused(crate::relayed::Refusal {
                        code: "unreachable",
                        message: "Logos is not answering right now; wait and try again shortly. Nothing was proposed and your deposit stays claimable.".to_owned(),
                    })));
                }
                Err(prob) => return Err(prob.message),
            };
            if nf_used {
                return Ok(Err(claim_refused(crate::relayed::Refusal {
                    code: "already_claimed",
                    message: "This deposit was claimed already: its claim nullifier is spent. Nothing was proposed.".to_owned(),
                })));
            }
        }
        // 6. Build the Names Wallet private call (checks float >= sponsor_amount and <= 16384 bytes).
        let built = match crate::attested::build_attested_claim_call(&crate::attested::AttestedCallInput {
            bridge_program: &p.bridge,
            token_program: &p.token_program,
            definition: &p.tok.definition,
            claimer: &p.claimer,
            eth_token: &p.eth_token,
            denom_index: p.denom_index,
            denom: p.denom,
            root: &p.root,
            leaf_index: p.mine.leaf_index,
            path: &p.path,
            secret: k,
            cfg_id: &p.cfg.cfg_id,
            source: &p.source,
            vault: &p.cfg.vault,
            evm_chain_id: p.cfg.evm_chain_id,
            anchor_block_hash: &p.anchor_hash,
            header_rlp: &p.header_rlp,
            proof: &p.parsed_proof,
            reveal_recipient: reveal,
            sponsor_amount: p.cfg.sponsor_amount,
            float: p.float,
        }) {
            Ok(b) => b,
            Err(r) => return Ok(Err(claim_refused(r))),
        };

        let recipient_kind = if reveal { "by_name" } else { "one_time" };
        let recipient_val = if reveal {
            Value::from(p.claimer_str)
        } else {
            Value::from(crate::lez::b58(&built.recipient_one_time.expect("one-time claim has blinded recipient")))
        };
        let result = json!({
            "event": "result",
            "ok": true,
            "message_bytes": built.message_bytes,
            "programs": built.call["programs"],
            "fee_payer": built.call["fee_payer"],
            "declared": built.call["declared"],
            "recipient": recipient_val,
            "recipient_kind": recipient_kind,
            "sponsored": built.sponsored,
            "sponsor": built.sponsor_amount.to_string(),
            "root": p.root_hex,
            "dry_run": true,
            "reads": { "eth": p.eth_reads, "lez": p.lez_reads },
        });
        let plan = json!({
            "event": "plan",
            "root": p.root_hex,
            "recipient": recipient_val,
            "recipient_kind": recipient_kind,
            "sponsored": built.sponsored,
            "sponsor": built.sponsor_amount.to_string(),
            "float": p.float.to_string(),
            "anchor": p.anchor_hex,
            "anchor_block": p.anchor_number,
            "leaf_index": p.mine.leaf_index,
        });
        Ok(Ok(Emitted { call: built.call, result, plan }))
    }

    // ── Deposits ────────────────────────────────────────────────────────

    /// A deposit request whose secret is the wallet's `RFP022/deposit` value for the next free
    /// index of (account, token, denomination). Stores the index, never the secret.
    pub(crate) fn names_deposit_request(&mut self, token: &str, denom_index: &str, account: &str) -> Result<Value, String> {
        let (t, row) = self.token_info(token)?;
        if let Some(why) = self.deposit_refusal(&row)? {
            return Err(why);
        }
        let i: usize = denom_index.trim().parse().map_err(|_| "denomination index must be a number")?;
        let denom_row = row["denoms"].get(i).ok_or_else(|| format!("{} has {} denominations", t.symbol, row["denoms"].as_array().map_or(0, Vec::len)))?.clone();
        let denom = units(denom_row["value"].as_str().unwrap_or(""))?;
        let fee = units(denom_row["deposit_fee"].as_str().unwrap_or("0")).unwrap_or(0);
        let (acct, written, kind) = match self.receive_account(account)? {
            Ok(x) => x,
            Err(needs) => return Ok(needs),
        };
        let v = util::lez_account(&acct)?;
        let d = self.deployment().clone();
        let cfg = hex32(&d.cfg_id)?;
        let ctx = wallet::deposit_context(&cfg, &t.eth_token, denom);
        let events = match self.read_events_for(&d, self.log_budget())? {
            crate::VaultEvents::Done { events, .. } => events,
            crate::VaultEvents::Reading { progress, .. } => {
                return Ok(json!({
                    "reading": progress.to_json(),
                    "message": progress.message(),
                }));
            }
        };
        self.restore_removed_receives(&d, &events)?;
        // Past every index this computer handed out (removed receives too: none is handed out twice) and
        // every index the vault shows used.
        let mut local_next = 0u64;
        let all = self.store().load()?;
        for x in all["deposits"].as_array().into_iter().chain(all["removed_deposits"].as_array()).flatten() {
            if x["account"] == acct.as_str()
                && x["eth_token"].as_str().is_some_and(|e| e.eq_ignore_ascii_case(&eth::addr_hex(&t.eth_token)))
                && x["denom_index"] == i as u64
            {
                if let Some(k) = x["key_index"].as_u64() {
                    let next_k = k.checked_add(1).ok_or_else(|| "saved deposit key index overflowed; check positions.json".to_owned())?;
                    local_next = local_next.max(next_k);
                }
            }
        }
        let mut first = 0u64;
        let mut used: Option<u64> = None;
        let mut batch: Vec<[u8; 32]>;
        loop {
            batch = match wallet::app_secret(&written, wallet::SCOPE_DEPOSIT, &ctx, wallet::TAG_DEPOSIT, first, wallet::BATCH)? {
                Values::Pending(req) => return Self::secret_needs(&req, wallet::SCOPE_DEPOSIT),
                Values::Granted(b) => b,
            };
            for (o, k) in batch.iter().enumerate() {
                let c = wallet::deposit_commitment(k, &v, &t.eth_token, denom, &cfg);
                if events.iter().any(|e| e.commitment == c) {
                    let idx = first.checked_add(o as u64).ok_or_else(|| "deposit key index overflowed".to_owned())?;
                    used = Some(idx);
                }
            }
            // Another batch only while used indexes reach its end (a gap of 20 ends the scan).
            let Some(batch_end) = first.checked_add(wallet::BATCH) else {
                return Err("deposit key index overflowed".to_owned());
            };
            if used.is_some_and(|u| u.saturating_add(DEFAULT_GAP) >= batch_end) {
                first = batch_end;
                continue;
            }
            break;
        }
        let next = match used {
            Some(u) => u.checked_add(1).ok_or_else(|| "deposit key index overflowed".to_owned())?,
            None => 0,
        }
        .max(local_next);
        let k = if next >= first && first.checked_add(wallet::BATCH).is_some_and(|end| next < end) {
            batch[(next - first) as usize]
        } else {
            match wallet::app_secret(&written, wallet::SCOPE_DEPOSIT, &ctx, wallet::TAG_DEPOSIT, next, 1)? {
                Values::Pending(req) => return Self::secret_needs(&req, wallet::SCOPE_DEPOSIT),
                Values::Granted(b) => b[0],
            }
        };
        let c = hex0x(&wallet::deposit_commitment(&k, &v, &t.eth_token, denom, &cfg));
        let mut stored = store::new_deposit(&eth::addr_hex(&t.eth_token), &t.symbol, i as u32, denom, &acct, kind, &c, "", "wallet");
        if let Some(o) = stored.as_object_mut() {
            o.remove("secret");
            o.insert("key_index".into(), Value::from(next));
            o.insert("derivation".into(), Value::from("names-app"));
            // The claim nullifiers (one-way images of k; public once claimed): `receive_status`
            // tells "claimed" from them without asking the wallet again.
            o.insert("nullifier".into(), Value::from(hex0x(&crate::relayed::claim_nullifier(&k, &v, &t.eth_token, denom))));
            o.insert("nullifier_pre_fix".into(), Value::from(hex0x(&crate::relayed::claim_nullifier_pre_fix(&k))));
        }
        let mut reply = self.deposit_reply(&t, i, denom, fee, &c, &stored, kind)?;
        if kind == "public" {
            // Shown before the person deposits: a public claim is not private.
            reply["not_private"] = crate::relayed::not_private_notice(Some(&written));
        }
        reply["derivation"] = json!({ "scheme": "names-app", "app": "lez_bridge", "scope": wallet::SCOPE_DEPOSIT, "account": written, "index": next });
        if let Some(text) = reply["export_text"].as_str() {
            reply["export_text"] = Value::from(text.replace(
                "Keep this computer's bridge data backed up: the secret that claims this deposit is stored only here.",
                "The secret that claims this deposit comes from your Names Wallet: restoring the wallet from its recovery phrase restores it.",
            ));
        }
        Ok(reply)
    }

    /// The account a wallet-made deposit is for: `Public/<id>` (a public account given to this app:
    /// its claim is the relayed public claim) or a private account (as before). `Err(needs)` while
    /// the person has something to approve in the Names app first.
    pub(crate) fn receive_account(&self, asked: &str) -> Result<Result<(String, String, &'static str), Value>, String> {
        let asked = asked.trim();
        if let Some(id) = asked.strip_prefix("Public/") {
            util::lez_account(id)?;
            let written = format!("Public/{id}");
            let (connected, accounts) = self.granted()?;
            if connected && !accounts.iter().any(|a| a["account"] == id && a["kind"] == "public") {
                // Names with `grant_add_account` asks the person to add it (one sheet); without it,
                // asking makes no request (the wallet answers "approved"), so: take access back.
                return match wallet::add_account(crate::relayed::ACCESS_REASON, &written)? {
                    Some(r) => Ok(Err(wallet::needs("public_account", &r, &format!("Approve adding {written} to this app's access in the Names app: deposits to it are claimed from your wallet, the bridge's relay pays the fee."))?)),
                    None => Ok(Ok((id.to_owned(), written, "public"))),
                };
            }
            if !connected {
                let r = wallet::request_access(crate::relayed::ACCESS_REASON, Some(&written)).map_err(|f| f.text())?;
                // Already given meanwhile (approved without a request): go on.
                if r["state"] == "approved" && r["accounts"].as_array().is_some_and(|l| l.iter().any(|a| a == written.as_str())) {
                    return Ok(Ok((id.to_owned(), written, "public")));
                }
                return Ok(Err(wallet::needs("connect", &r, &format!("Approve this app in the Names app and give it your public account {written}: deposits to it are claimed from your wallet, the bridge's relay pays the fee."))?));
            }
            return Ok(Ok((id.to_owned(), written, "public")));
        }
        if let Some(n) = self.wallet_gate(false)? {
            return Ok(Err(n));
        }
        let acct = self.names_account(asked)?;
        let written = format!("Private/{acct}");
        Ok(Ok((acct, written, "private")))
    }

    // ── Claims ──────────────────────────────────────────────────────────

    pub(crate) fn names_claim_plan(&mut self, id: &str) -> Result<Value, String> {
        self.give_back_refused_waits()?;
        let d = self.store().deposit(id)?;
        let built = match self.names_claim_call(&d, false)? {
            Err(n) if n.get("reading").is_some() => {
                return Ok(json!({
                    "ok": false,
                    "wallet": "names",
                    "reading": n["reading"],
                    "message": n["message"],
                }));
            }
            other => other,
        };
        let now_s = crate::delay::now_s();
        let delay_state = if built.is_ok() && d["claimed"] != true {
            Some(crate::delay::ensure_deposit_claim_after(&self.store(), id, now_s)?)
        } else {
            crate::delay::get_deposit_claim_delay(&self.store(), id)?
        };
        let status = self.deposits_now().ok().and_then(|v| v["deposits"].as_array()?.iter().find(|x| x["id"] == id).cloned()).unwrap_or(Value::Null);
        let claim_after = delay_state.as_ref().map(|s| s.ready_at).or_else(|| status["claim_after"].as_u64());
        let early = claim_after.is_none_or(|t| now_s < t);
        let override_recorded = delay_state.as_ref().is_some_and(|s| s.early_override) || d["claim_early"] == true;
        let mut choices = json!({ "flow": "claim" });
        if let Some(n) = status["anonymity_set"].as_u64() {
            choices["anonymity_set"] = Value::from(n);
        }
        if let Some(n) = status["recent_others"].as_u64() {
            choices["recent_others"] = Value::from(n);
        }
        if override_recorded {
            choices["claim_early"] = Value::from(true);
        }
        let mut v = json!({
            "deposit": public_view(&status), "wallet": "names", "claim_early": early,
            "claim_after": claim_after,
            "claim_delay": delay_state.as_ref().map_or(Value::Null, |s| s.to_claim_json(now_s)),
            "privacy": privacy::report(&choices)?,
            "proving": crate::proving_note(&self.cfg), "sends_enabled": true,
            "approval": "Your Names app shows what this claim does, simulated by your wallet, and asks you to approve. Your wallet proves it on this computer after you approve; this app never proves.",
        });
        // Asked only when the bridge's own float doesn't pay: then a person without LEZ needs the relay.
        let float_pays = built.as_ref().is_ok_and(|e| e.result["sponsored"] == true);
        if d["claimed"] != true && d["account_kind"] != "public" && !float_pays && built.is_ok() {
            v["relay_pays"] = self.relay_pays_view(id);
        }
        match built {
            Ok(e) => {
                v["ok"] = Value::from(true);
                v["error"] = Value::Null;
                v["recipient"] = e.result["recipient"].clone();
                v["recipient_kind"] = e.result["recipient_kind"].clone();
                v["sponsored"] = e.result["sponsored"].clone();
                v["sponsor"] = e.result["sponsor"].clone();
                v["root"] = e.result["root"].clone();
                v["call"] = json!({ "programs": e.call["programs"], "accounts": e.call["accounts"].as_array().map_or(0, Vec::len),
                                    "message_bytes": e.result["message_bytes"], "declared": e.call["declared"], "fee_payer": e.call["fee_payer"] });
                if let Some(reads) = e.result.get("reads") {
                    v["reads"] = reads.clone();
                }
                let _ = e.plan;
            }
            Err(n) if n.get("needs").is_some() => {
                v["ok"] = Value::from(false);
                v["needs"] = n;
            }
            Err(n) => {
                let error = n["error"].clone();
                if error["code"] == "already_claimed" && d["claimed"] != true {
                    let mut dd = d.clone();
                    dd["claimed"] = Value::from(true);
                    self.store().put_deposit(dd)?;
                }
                v["ok"] = Value::from(false);
                v["error"] = error;
            }
        }
        Ok(v)
    }

    pub(crate) fn names_claim(&mut self, id: &str, options: &Value) -> Result<Value, String> {
        self.give_back_refused_waits()?;
        let d = self.store().deposit(id)?;
        // Asked again for a deposit whose claim is already with the wallet: that job (never blocked by delay).
        let running = self.wstate()?["jobs"].as_array().and_then(|l| l.iter().rev().find(|j| j["kind"] == "claim" && j["subject"] == id && j["state"] == "running" && j["overdue"] != true).cloned());
        if let Some(j) = running {
            return self.wallet_job(j["id"].as_str().unwrap_or_default());
        }
        // A proposal that got no answer may be waiting in the Names app (approved, the wallet
        // proves and sends it itself): not proposed again while it may still be there.
        let ukey = format!("claim:{id}");
        let uncertain_at = self.wstate()?["private_uncertain"][&ukey].as_u64();
        if let Some(at) = uncertain_at {
            if crate::retry::clock::now_ms().saturating_sub(at) <= crate::relayed::UNCERTAIN_MS && options[crate::relayed::AFTER_UNCERTAIN] != true {
                return Err(Self::claim_uncertain_words());
            }
        }
        let resending_after_uncertain = uncertain_at.is_some();
        let relay = if options["relay"] == true { Some(self.relay_for_claim()?) } else { None };
        let reveal = options["reveal_recipient"] == true;
        let mut choices = json!({ "flow": "claim", "confirm_weaker": options["confirm_weaker"] == true });
        if reveal {
            choices["reveal_recipient"] = Value::from(true);
        }
        if options["claim_early"] == true {
            choices["claim_early"] = Value::from(true);
        }
        privacy::require_confirmation(&choices)?;
        // Step 1: Verify the deposit's material is ready BEFORE asking the wallet or running CLI
        // emit, so an unanchored deposit never draws and a waiting deposit never asks the wallet
        // for a secret or shells out to --emit-call.
        enum ReadyClaim {
            Native(PreparedNativeClaim),
            Cli { leaves: PathBuf, dir: PathBuf, anchor: String, index: u64 },
        }
        let ready = if self.cfg.cli.is_none() {
            match self.prepare_native_claim_material(&d, None)? {
                Ok(p) => ReadyClaim::Native(p),
                Err(n) if n.get("needs").is_some() || n.get("reading").is_some() => return Ok(n),
                Err(n) => {
                    if n["error"]["code"] == "already_claimed" && d["claimed"] != true {
                        let mut dd = d.clone();
                        dd["claimed"] = Value::from(true);
                        self.store().put_deposit(dd)?;
                    }
                    return Err(n["error"]["message"].as_str().unwrap_or("the claim was refused before anything was proposed").to_owned());
                }
            }
        } else {
            if d["claimed"] == true {
                return Err("This deposit was already claimed; nothing was sent.".to_owned());
            }
            match self.claim_material(&d)? {
                crate::ClaimMaterial::Ready { leaves, dir, anchor, leaf_index, .. } => {
                    ReadyClaim::Cli { leaves, dir, anchor, index: leaf_index }
                }
                crate::ClaimMaterial::Reading(progress) => {
                    return Ok(json!({
                        "reading": progress.to_json(),
                        "message": progress.message(),
                    }));
                }
            }
        };
        // Step 2: Enforce the privacy delay gate BEFORE asking the wallet for access/secret or
        // running CLI --emit-call.
        let now_s = crate::delay::now_s();
        let delay_state = if resending_after_uncertain {
            // A resent proposal after a Round 28 marker keeps the deposit's existing draw and
            // never starts a new 1–48 h wait.
            crate::delay::get_deposit_claim_delay(&self.store(), id)?
        } else {
            Some(crate::delay::ensure_deposit_claim_after(&self.store(), id, now_s)?)
        };
        let mut used_early = false;
        if let Some(delay_state) = delay_state {
            if !delay_state.early_override {
                if crate::delay::check_claim_gate(&delay_state, options, now_s)? {
                    used_early = true;
                    choices["claim_early"] = Value::from(true);
                }
            } else {
                choices["claim_early"] = Value::from(true);
            }
        }
        // A proof made earlier for this relay is sent again: nothing to approve or prove.
        if let Some(kept) = relay.as_ref().and_then(|o| self.relay_proof(id).filter(|k| k.payer == o.payer)) {
            if used_early {
                crate::delay::record_deposit_claim_early(&self.store(), id, now_s)?;
            }
            let mut r = self.relay_record(relay.as_ref().unwrap(), &kept.nullifier);
            r["proven"] = Value::from(true);
            r["reused"] = Value::from(true);
            let now = now_ms();
            let record = json!({
                "id": format!("wr-{now}"), "kind": "claim", "subject": id, "request": null, "started": now, "finished": null, "state": "running", "phase": "submit",
                "meta": json!({ "deposit": id, "symbol": d["symbol"], "denom": d["denom"], "privacy": privacy::report(&choices)?["level"] }),
                "prove_estimate_s": 0, "relay": r,
            });
            let mut st = self.wstate()?;
            st["jobs"].as_array_mut().unwrap().push(record.clone());
            self.put_wstate(&st)?;
            return self.wallet_job(record["id"].as_str().unwrap_or_default());
        }
        // Step 3: Gate passed — now ask the wallet for access/secret and build/emit the call.
        if let Some(n) = self.wallet_gate(true)? {
            return Ok(n);
        }
        let k = match self.deposit_secret(&d)? {
            Ok(k) => SecretKey(k),
            Err(n) => return Ok(n),
        };
        let built = match ready {
            ReadyClaim::Native(p) => self.finish_native_claim_call(p, &k.0, reveal, true)?,
            ReadyClaim::Cli { leaves, dir, anchor, index } => self.emit_cli_claim_call(&d, &k.0, &leaves, &dir, &anchor, index, reveal)?,
        };
        let relay_record = match &relay {
            None => Value::Null,
            Some(o) => {
                let claimer = util::lez_account(d["account"].as_str().unwrap_or_default().trim_start_matches("Private/"))?;
                let nf = crate::attested::nullifier(&k.0, &claimer, &util::eth_address(d["eth_token"].as_str().unwrap_or_default())?, units(d["denom"].as_str().unwrap_or_default())?);
                self.relay_record(o, &hex0x(&nf))
            }
        };
        let e = match built {
            Ok(e) => e,
            Err(n) if n.get("needs").is_some() || n.get("reading").is_some() => return Ok(n),
            Err(n) => {
                if n["error"]["code"] == "already_claimed" && d["claimed"] != true {
                    let mut dd = d.clone();
                    dd["claimed"] = Value::from(true);
                    self.store().put_deposit(dd)?;
                }
                return Err(n["error"]["message"].as_str().unwrap_or("the claim was refused before anything was proposed").to_owned());
            }
        };
        if used_early {
            crate::delay::record_deposit_claim_early(&self.store(), id, now_s)?;
        }
        let decimals = self.deployment().token(d["symbol"].as_str().unwrap_or("")).map(|t| t.decimals).unwrap_or(18);
        let summary = format!(
            "Claim {} {} from {} (deposit {id})",
            format_amount(units(d["denom"].as_str().unwrap_or("0")).unwrap_or(0), decimals),
            d["symbol"].as_str().unwrap_or(""),
            if self.deployment().chain_id == 11_155_111 { "Sepolia" } else { "Ethereum" }
        );
        // Record the uncertain marker BEFORE proposing so a crash mid-call cannot propose twice on restart.
        let mut pre_st = self.wstate()?;
        let had_uncertain_obj = pre_st["private_uncertain"].is_object();
        if !had_uncertain_obj {
            pre_st["private_uncertain"] = json!({});
        }
        pre_st["private_uncertain"][&ukey] = Value::from(crate::retry::clock::now_ms());
        self.put_wstate(&pre_st)?;
        let (method, call) = match &relay {
            Some(o) => (crate::relay_private::METHOD, Self::relayed_private_call(&e.call, o)),
            None => ("propose_private_call", e.call.clone()),
        };
        let r = match wallet::names_try(method, json!([wallet::private_written(d["account"].as_str().unwrap_or_default()), call.to_string(), summary])) {
            Ok(r) => r,
            Err(wallet::Fail::NoAnswer) => {
                return Err(Self::claim_uncertain_words());
            }
            Err(f) => {
                // Definitively not taken by the wallet (busy / unreachable / refused): clear marker.
                let mut st = self.wstate()?;
                if let Some(m) = st["private_uncertain"].as_object_mut() {
                    m.remove(&ukey);
                    if !had_uncertain_obj && m.is_empty() {
                        st["private_uncertain"] = Value::Null;
                    }
                }
                let _ = self.put_wstate(&st);
                return Err(f.text());
            }
        };
        drop(e);
        // Atomically replace the uncertain marker with the running wallet job record.
        let rid = r["request"].as_str().ok_or("the Names Wallet gave no request id")?.to_owned();
        let now = now_ms();
        let record = json!({
            "id": format!("wr-{now}"), "kind": "claim", "subject": id, "request": rid, "started": now, "finished": null,
            "state": "running", "phase": "approve",
            "meta": json!({ "deposit": id, "symbol": d["symbol"], "denom": d["denom"], "privacy": privacy::report(&choices)?["level"] }),
            "prove_estimate_s": config::CLAIM_PROOF_ESTIMATE_S,
            "relay": relay_record,
        });
        let mut st = self.wstate()?;
        if let Some(m) = st["private_uncertain"].as_object_mut() {
            m.remove(&ukey);
            if !had_uncertain_obj && m.is_empty() {
                st["private_uncertain"] = Value::Null;
            }
        }
        st["jobs"].as_array_mut().unwrap().push(record.clone());
        self.put_wstate(&st)?;
        Ok(wallet::job_view(&record, Some(&r), now))
    }

    fn claim_uncertain_words() -> String {
        "Your Names Wallet didn't answer in time, so this claim may be waiting in the Names app. If it is there, approve or reject it there (approved, the wallet proves and sends it itself, and this deposit then shows as claimed). This app doesn't propose it again for 11 minutes. Nothing was sent from here.".to_owned()
    }

    // ── Wallet jobs ─────────────────────────────────────────────────────

    fn new_wallet_job(&self, kind: &str, subject: &str, request: &Value, meta: Value) -> Result<Value, String> {
        let rid = request["request"].as_str().ok_or("the Names Wallet gave no request id")?.to_owned();
        let now = now_ms();
        let record = json!({
            "id": format!("wr-{now}"), "kind": kind, "subject": subject, "request": rid, "started": now, "finished": null,
            "state": "running", "phase": "approve", "meta": meta, "prove_estimate_s": config::CLAIM_PROOF_ESTIMATE_S,
        });
        let mut st = self.wstate()?;
        st["jobs"].as_array_mut().unwrap().push(record.clone());
        self.put_wstate(&st)?;
        Ok(wallet::job_view(&record, Some(request), now))
    }

    /// One wallet job, its state asked of the wallet while it runs (and kept once it ended).
    pub(crate) fn wallet_job(&self, id: &str) -> Result<Value, String> {
        let mut st = self.wstate()?;
        let list = st["jobs"].as_array_mut().unwrap();
        let rec = list.iter_mut().find(|j| j["id"] == id).ok_or_else(|| format!("there is no job {id}"))?;
        if rec["state"] != "running" {
            let learned = self.learn_block(rec);
            let view = wallet::job_view(rec, rec.get("last_status"), now_ms());
            if learned {
                self.put_wstate(&st)?;
            }
            return Ok(view);
        }
        // A poll: asked once. Busy or silent, the job is shown as last known, with a note.
        let sent = rec["sent_tx"].is_string();
        let proven = rec["relay"]["proven"] == true && !sent;
        let status = match if sent { Ok(rec["last_status"].clone()) } else if proven { Ok(json!({ "state": "done" })) } else { wallet::names_once("request_status", json!([rec["request"]])) } {
            Ok(s) => s,
            Err(f) if f.transient() => {
                let mut view = wallet::job_view(rec, rec.get("last_status"), now_ms());
                view["note"] = Value::from(format!("Asking your Names Wallet how this stands: {}. Asking again shortly.", f.short()));
                return Ok(view);
            }
            Err(f) => return Err(f.text()),
        };
        // The proof's clock starts when the wallet first says it proves.
        if status["phase"] == "prove" && rec["prove_since"].is_null() {
            rec["prove_since"] = Value::from(now_ms());
        }
        // "Failed" with a transaction that LEZ did not refuse: the wallet stopped waiting before a
        // block came. It may still land, so LEZ is asked about it from here on.
        let mut waiting = None;
        let relayed = rec["relay"].is_object() && !sent && status["state"] == "done";
        let status = if relayed {
            let (s, note) = self.relay_private_step(rec, &status);
            if s["state"] == "running" && rec["sent_tx"].is_null() {
                let mut view = wallet::job_view(rec, Some(&s), now_ms());
                view["note"] = note.map_or(Value::Null, Value::from);
                view["relayed"] = Value::from(true);
                self.put_wstate(&st)?;
                return Ok(view);
            }
            waiting = note;
            s
        } else if sent || (status["state"] == "failed" && status["tx"].as_str().is_some_and(|t| !t.is_empty()) && !status["error"].as_str().unwrap_or("").contains("reverted")) {
            let (s, note) = self.follow_sent_tx(rec, status);
            waiting = note;
            s
        } else {
            status
        };
        let mut view = wallet::job_view(rec, Some(&status), now_ms());
        if let Some(note) = waiting {
            view["waiting_for_block"] = Value::from(true);
            view["note"] = Value::from(note);
        }
        view["overdue"] = rec["overdue"].clone();
        rec["last_status"] = json!({ "state": status["state"], "check": status["check"], "phase": status["phase"], "tx": status["tx"], "error": status["error"], "block": status["block"] });
        if view["state"] == "done" && self.learn_block(rec) {
            view["result"]["block"] = rec["last_status"]["block"].clone();
        }
        if view["state"] != "running" {
            if rec["relay"].is_object() && (view["state"] == "done" || sent) {
                self.forget_relay_proof(rec["subject"].as_str().unwrap_or_default());
            }
            rec["state"] = view["state"].clone();
            rec["phase"] = view["phase"].clone();
            rec["finished"] = view["finished"].clone();
        }
        self.put_wstate(&st)?;
        Ok(view)
    }

    /// The wallet says "done" with a transaction and no block; what follows (is this burn in the
    /// bridge's update yet?) goes by the block, so LEZ is asked for it: at the end, and while it
    /// doesn't answer, again at most every 10 seconds. True: `rec` changed and needs saving.
    fn learn_block(&self, rec: &mut Value) -> bool {
        let s = &rec["last_status"];
        let Some(tx) = s["tx"].as_str().map(|t| t.trim_start_matches("0x").to_owned()).filter(|t| !t.is_empty()) else { return false };
        let now = crate::retry::clock::now_ms();
        if s["state"] != "done" || s["block"].is_u64() || rec["last_block_ask_at"].as_u64().is_some_and(|t| now >= t && now - t < 10_000) {
            return false;
        }
        rec["last_block_ask_at"] = Value::from(now);
        if let Some(block) = self.lez_read_rpc_for(self.deployment()).ok().and_then(|rpc| crate::lez::tx_block(rpc.as_ref(), &tx).ok().flatten()) {
            rec["last_status"]["block"] = Value::from(block);
        }
        true
    }

    /// A transaction the wallet sent and gave up on: the status as LEZ tells it, and what to say
    /// while no block holds it yet: never "failed", only `overdue` after 30 minutes.
    fn follow_sent_tx(&self, rec: &mut Value, status: Value) -> (Value, Option<String>) {
        let now = crate::retry::clock::now_ms();
        if rec["sent_tx"].is_null() {
            rec["sent_tx"] = status["tx"].clone();
            rec["sent_at"] = Value::from(now);
        }
        let tx = rec["sent_tx"].as_str().unwrap_or_default().trim_start_matches("0x").to_owned();
        let with = |state: &str, error: Value| json!({ "state": state, "check": status["check"], "phase": "confirm", "tx": rec["sent_tx"], "error": error });
        let waiting = |note: &str| (with("running", Value::Null), Some(note.to_owned()));
        let waited = now.saturating_sub(rec["sent_at"].as_u64().unwrap_or(now));
        let overdue = waited >= crate::jobs::OVERDUE_MS;
        let note = if overdue { crate::jobs::overdue_note(rec["kind"].as_str().unwrap_or_default(), waited) } else { crate::jobs::WAITING_FOR_BLOCK_NOTE.to_owned() };
        if rec["last_tx_check_at"].as_u64().is_some_and(|t| now >= t && now - t < crate::jobs::tx_check_every_ms(t.saturating_sub(rec["sent_at"].as_u64().unwrap_or(t)))) {
            return waiting(&note);
        }
        let outage = |after| crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, after);
        let out = match self.lez_read_rpc_for(self.deployment()) {
            Err(_) => waiting(&outage(None)),
            Ok(rpc) => match crate::lez::tx_block(rpc.as_ref(), &tx) {
                Err(p) => waiting(&outage(p.retry_after)),
                Ok(Some(block)) => match crate::lez::tx_receipt_cached(rpc.as_ref(), &tx) {
                    Err(p) => waiting(&outage(p.retry_after)),
                    Ok((crate::lez::TxReceipt::Reverted, _)) => (with("failed", Value::from(format!("Logos block {block} holds it, but it was refused there; nothing changed"))), None),
                    Ok(_) => {
                        let mut done = with("done", Value::Null);
                        done["block"] = Value::from(block);
                        (done, None)
                    }
                },
                Ok(None) => waiting(&note),
            },
        };
        rec["last_tx_check_at"] = Value::from(now);
        rec["overdue"] = Value::from(overdue && out.1.is_some());
        out
    }

    /// Skipping the random wait is recorded when a claim is checked or proposed. If the wallet then refused that claim
    /// (rejected, expired, or cancelled) before anything was sent or handed to the relay, nothing was published: the
    /// person gets the choice (and the time drawn before) back.
    pub(crate) fn give_back_refused_waits(&self) -> Result<(), String> {
        let all = self.store().load()?;
        let mut skipped: Vec<(String, u64)> = all["deposits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["claim_early"] == true && d["claimed"] != true)
            .filter_map(|d| Some((d["id"].as_str()?.to_owned(), d["claim_early_at"].as_u64()?)))
            .collect();
        if let Some(map) = all["claim_delays"].as_object() {
            for (id, entry) in map {
                if entry["claim_early"] == true {
                    if let Some(at) = entry["claim_early_at"].as_u64() {
                        if !skipped.iter().any(|(x, _)| x == id) {
                            skipped.push((id.clone(), at));
                        }
                    }
                }
            }
        }
        if skipped.is_empty() {
            return Ok(());
        }
        let mut given_back: Vec<String> = Vec::new();
        if self.names_mode() {
            let jobs = self.wallet_jobs()?; // newest first
            for (id, at) in &skipped {
                let last = jobs.iter().find(|j| j["kind"] == "claim" && j["subject"] == id.as_str());
                let refused = last.is_some_and(|j| {
                    ((j["state"] == "cancelled" && j["error"]["code"] == "wallet_rejected") || j["error"]["code"] == "relay_refused")
                        && j["started"].as_u64().is_some_and(|t| t / 1_000 >= *at)
                });
                if refused {
                    crate::delay::forget_deposit_claim_early(&self.store(), id)?;
                    given_back.push(id.clone());
                }
            }
        }
        let mut st = self.wstate()?;
        let mut wstate_dirty = false;
        let snapshot = st.clone();
        if let Some(rjobs) = st["relayed_jobs"].as_array_mut() {
            for (id, at) in &skipped {
                if given_back.iter().any(|g| g == id) {
                    continue;
                }
                if let Some(last) = rjobs
                    .iter_mut()
                    .rev()
                    .find(|j| crate::relayed::job_deposit_id(j).as_deref() == Some(id.as_str()))
                {
                    let refused = last["state"] == "cancelled"
                        && last["error"]["code"] == "wallet_rejected"
                        && last["wait_given_back"] != true
                        && last["started"].as_u64().is_some_and(|t| t / 1_000 >= *at)
                        && !crate::relayed::job_ever_relayed_or_uncertain(last, &snapshot);
                    if refused {
                        crate::delay::forget_deposit_claim_early(&self.store(), id)?;
                        last["wait_given_back"] = Value::from(true);
                        wstate_dirty = true;
                    }
                }
            }
        }
        if wstate_dirty {
            self.put_wstate(&st)?;
        }
        Ok(())
    }

    pub(crate) fn wallet_jobs(&self) -> Result<Vec<Value>, String> {
        let ids: Vec<String> = self.wstate()?["jobs"].as_array().cloned().unwrap_or_default().iter().filter_map(|j| j["id"].as_str().map(str::to_owned)).collect();
        let mut out: Vec<Value> = ids.iter().filter_map(|id| self.wallet_job(id).ok()).collect();
        out.reverse();
        Ok(out)
    }

    pub(crate) fn cancel_wallet_job(&self, id: &str) -> Result<Value, String> {
        let st = self.wstate()?;
        let rec = st["jobs"].as_array().unwrap().iter().find(|j| j["id"] == id).cloned().ok_or_else(|| format!("there is no job {id}"))?;
        let view = self.wallet_job(id)?;
        if view["can_cancel"] != true {
            return Err("it is being sent (or has ended): the wallet can't take it back now".to_owned());
        }
        wallet::names("cancel_request", json!([rec["request"]]))?;
        self.wallet_job(id)
    }

    // ── Redemption ──────────────────────────────────────────────────────

    /// Exit commitments from the wallet's `RFP022/exit` values; pieces burn from the private
    /// account the wallet gave this app (the wallet checks its balance when it simulates).
    pub(crate) fn names_plan_redeem(&mut self, token: &str, amount: &str, eth_to: &str, relay_index: &str) -> Result<Value, String> {
        let (t, row) = self.token_info(token)?;
        let value = util::parse_amount(amount, t.decimals)?;
        let to = util::eth_address(eth_to)?;
        if util::bad_checksum(eth_to) {
            return Err("that address's capital letters don't match its checksum: it probably has a typo. Copy it again".to_owned());
        }
        let d = self.deployment().clone();
        if to == [0; 20] || to == d.vault {
            return Err("the zero address and the vault itself can't receive a release".to_owned());
        }
        let relay_index: usize = relay_index.trim().parse().map_err(|_| "relay fee choice must be 0 (none) or a menu number".to_owned())?;
        let denoms: Vec<u128> = row["denoms"].as_array().unwrap().iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect();
        let s = crate::plan::split(value, &denoms)?;
        if s.pieces.is_empty() {
            return Err(format!("the smallest amount the bridge redeems is {} {}", format_amount(*denoms.iter().min().unwrap_or(&0), t.decimals), t.symbol));
        }
        if let Some(n) = self.wallet_gate(true)? {
            return Ok(n);
        }
        let acct = self.names_account("")?;
        // Without the vault, its fees and whether it can pay out are unknown: no plan on a guess.
        let vault = self.registry_now().map(|r| r["vault"].clone()).unwrap_or(Value::Null);
        if vault.is_null() {
            return Err("Ethereum can't be read right now, so the fees and the payout can't be checked. Nothing was planned; try again in a moment.".to_owned());
        }
        let exits_possible = vault["exits_possible"] == true;
        // Sync the deployment's LEZ block cache to the tip before choosing exit indexes so a
        // restored wallet with an empty local `exit_next` skips every index whose E was already
        // burned on chain. Skip syncing completely when nothing can be proposed (`exits_possible`
        // is false): plan from local `exit_next` only.
        let cache = if exits_possible {
            match self.sync_lez_blocks(&d) {
                Ok(crate::lez_blocks::SyncOutcome::Done(c)) => Some(c),
                Ok(crate::lez_blocks::SyncOutcome::Reading(progress)) => {
                    return Ok(json!({
                        "reading": progress.to_json(),
                        "message": progress.message(),
                    }));
                }
                Err(e) => return Err(format!("Could not read the bridge's Logos blocks to plan a fresh exit: {e}; nothing was planned.")),
            }
        } else {
            None
        };
        let cfg = hex32(&d.cfg_id)?;
        let mut warnings: Vec<String> = vec!["Your Names Wallet checks that you hold this amount before anything is sent.".to_owned()];
        if let Ok(eth) = self.eth() {
            if let Ok(n) = eth.code_len(&to) {
                if n > 0 {
                    warnings.push("This recipient is a contract. Make sure it can receive the token: the recipient is fixed when you burn.".to_owned());
                }
            }
        }
        let st = self.wstate()?;
        let mut next_of: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
        let mut pieces = Vec::new();
        let mut self_relay = false;
        for (i, count) in &s.pieces {
            let denom = denoms[*i];
            let menu: Vec<u128> = row["denoms"][*i]["relay_fee_menu"].as_array().map(|m| m.iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect()).unwrap_or_default();
            let relay_fee = if relay_index == 0 {
                self_relay = true;
                0
            } else {
                *menu.get(relay_index - 1).ok_or_else(|| format!("the relay-fee menu for {} {} has {} choice(s)", format_amount(denom, t.decimals), t.symbol, menu.len()))?
            };
            let withdraw_fee = units(row["denoms"][*i]["withdraw_fee"].as_str().unwrap_or("0")).unwrap_or(0);
            let receive_piece = denom
                .checked_sub(withdraw_fee)
                .and_then(|r| r.checked_sub(relay_fee))
                .ok_or_else(|| {
                    format!(
                        "the vault's withdraw and relay fees exceed the {} {} denomination; refusing to plan a redemption",
                        format_amount(denom, t.decimals),
                        t.symbol
                    )
                })?;
            let key = format!("exit/{acct}/{}/{denom}/{}/{relay_fee}", eth::addr_hex(&t.eth_token), eth::addr_hex(&to));
            let local_next = *next_of.entry(key.clone()).or_insert_with(|| st["exit_next"][&key].as_u64().unwrap_or(0));
            let ctx = wallet::exit_context(&cfg, &t.eth_token, denom, &to, relay_fee);
            let need = *count as u64;
            local_next
                .checked_add(need)
                .ok_or_else(|| "saved exit key index overflowed; check wallet.json".to_owned())?;
            let (start, values) = match cache.as_ref().filter(|c| !c.blocks.is_empty()) {
                None => {
                    let v = match wallet::app_secret(&acct, wallet::SCOPE_EXIT, &ctx, wallet::TAG_EXIT, local_next, need)? {
                        Values::Pending(req) => return Self::secret_needs(&req, wallet::SCOPE_EXIT),
                        Values::Granted(v) => v,
                    };
                    (local_next, v)
                }
                Some(cache) => {
                    let mut first = 0u64;
                    let mut used: Option<u64> = None;
                    let mut batch: Vec<[u8; 32]>;
                    loop {
                        batch = match wallet::app_secret(&acct, wallet::SCOPE_EXIT, &ctx, wallet::TAG_EXIT, first, wallet::BATCH)? {
                            Values::Pending(req) => return Self::secret_needs(&req, wallet::SCOPE_EXIT),
                            Values::Granted(v) => v,
                        };
                        for (o, k) in batch.iter().enumerate() {
                            let e = wallet::exit_commitment(k, &to, &t.eth_token, denom, relay_fee, &cfg);
                            if cache.find_commitment(&e).is_some() {
                                let idx = first.checked_add(o as u64).ok_or_else(|| "exit key index overflowed".to_owned())?;
                                used = Some(idx);
                            }
                        }
                        let Some(batch_end) = first.checked_add(wallet::BATCH) else {
                            return Err("exit key index overflowed".to_owned());
                        };
                        let candidate = match used {
                            Some(u) => u.checked_add(1).ok_or_else(|| "exit key index overflowed".to_owned())?,
                            None => 0,
                        }
                        .max(local_next);
                        let candidate_end = candidate
                            .checked_add(need)
                            .ok_or_else(|| "saved exit key index overflowed; check wallet.json".to_owned())?;
                        if used.is_some_and(|u| u.saturating_add(DEFAULT_GAP) >= batch_end) || candidate_end > batch_end {
                            first = batch_end;
                            continue;
                        }
                        break;
                    }
                    let start = match used {
                        Some(u) => u.checked_add(1).ok_or_else(|| "exit key index overflowed".to_owned())?,
                        None => 0,
                    }
                    .max(local_next);
                    let start_end = start
                        .checked_add(need)
                        .ok_or_else(|| "saved exit key index overflowed; check wallet.json".to_owned())?;
                    let v = if start >= first && first.checked_add(wallet::BATCH).is_some_and(|be| start_end <= be) {
                        batch[(start - first) as usize..(start_end - first) as usize].to_vec()
                    } else {
                        match wallet::app_secret(&acct, wallet::SCOPE_EXIT, &ctx, wallet::TAG_EXIT, start, need)? {
                            Values::Pending(req) => return Self::secret_needs(&req, wallet::SCOPE_EXIT),
                            Values::Granted(v) => v,
                        }
                    };
                    (start, v)
                }
            };
            let next_after = start
                .checked_add(need)
                .ok_or_else(|| "saved exit key index overflowed; check wallet.json".to_owned())?;
            for (o, k) in values.iter().enumerate() {
                let piece_index = start
                    .checked_add(o as u64)
                    .ok_or_else(|| "exit key index overflowed".to_owned())?;
                let e = wallet::exit_commitment(k, &to, &t.eth_token, denom, relay_fee, &cfg);
                pieces.push(json!({
                    "denom_index": i, "denom": denom.to_string(), "denom_text": format_amount(denom, t.decimals),
                    "from": acct, "from_kind": "private", "relay_fee": relay_fee.to_string(), "relay_fee_text": format_amount(relay_fee, t.decimals),
                    "withdraw_fee": withdraw_fee.to_string(), "receive": receive_piece.to_string(),
                    "receive_text": format_amount(receive_piece, t.decimals), "exit_commitment": hex0x(&e),
                    "release_nullifier": hex0x(&wallet::release_nullifier(k)), "key_index": piece_index, "index_key": key, "burned": false, "request": null,
                }));
            }
            next_of.insert(key, next_after);
        }
        let receive: u128 = pieces
            .iter()
            .filter_map(|p| units(p["receive"].as_str()?).ok())
            .try_fold(0u128, |acc, v| acc.checked_add(v))
            .ok_or_else(|| "redemption total overflowed".to_owned())?;
        let mut payout = Value::Null;
        let mut choices = json!({ "flow": "redeem" });
        if self_relay {
            choices["self_relay"] = Value::from(true);
        }
        if exits_possible {
            let (needs, said) = self.payout_before_burn(self.deployment());
            payout = needs;
            warnings.extend(said);
        }
        if s.remainder > 0 {
            warnings.push(format!("{} {} is not a denomination and stays in your wallet.", format_amount(s.remainder, t.decimals), t.symbol));
        }
        let plan = json!({
            "id": format!("rdm-{}", now_ms()), "symbol": t.symbol, "eth_token": eth::addr_hex(&t.eth_token), "eth_to": util::checksum_address(&to), "pieces": pieces,
            "amount_text": format_amount(value - s.remainder, t.decimals), "receive_text": format_amount(receive, t.decimals), "relay_fee_index": relay_index,
            "warnings": warnings, "exits_possible": exits_possible, "payout": payout, "wallet": "names", "deployment": self.deployment().name,
            "blocked": if exits_possible { Value::Null } else { Value::from(format!("{} A burn approved in your wallet would destroy your wrapped tokens for good, so this app only builds the call and does not propose it.", crate::no_release_line(self.deployment()))) },
            "privacy": privacy::report(&choices)?, "created": now_ms(),
        });
        self.store().put_redeem(plan.clone())?;
        Ok(public_view(&plan))
    }

    /// Proposes the plan's next piece as a private call (one at a time: the wallet keeps at most
    /// 4 waiting requests per app). On a vault that can never release, builds it only.
    pub(crate) fn names_redeem(&mut self, plan_id: &str, options: &Value) -> Result<Value, String> {
        let mut plan = self.store().redeem(plan_id)?;
        let mut choices = plan["privacy"]["weakened_by"].as_array().cloned().unwrap_or_default().iter().fold(json!({ "flow": "redeem" }), |mut c, o| {
            if let Some(k) = o["key"].as_str() {
                c[k] = Value::from(true);
            }
            c
        });
        choices["confirm_weaker"] = Value::from(options["confirm_weaker"] == true);
        privacy::require_confirmation(&choices)?;
        if let Some(n) = self.wallet_gate(true)? {
            return Ok(n);
        }
        let pos = plan["pieces"].as_array().unwrap().iter().position(|p| p["request"].is_null()).ok_or("every piece of this plan was proposed already")?;
        let p = plan["pieces"][pos].clone();
        let d = self.deployment().clone();
        let symbol = plan["symbol"].as_str().unwrap_or("").to_owned();
        let definition_str = d.token(&symbol)?.definition.clone();
        let bridge = util::lez_account(&d.bridge_program)?;
        let token_program = util::lez_account(&d.token_program)?;
        let definition = util::lez_account(&definition_str)?;
        let amount = units(p["denom"].as_str().unwrap_or_default())?;
        let exit_e = hex32(p["exit_commitment"].as_str().unwrap_or_default())?;
        let call = crate::sendback::private_burn_call(&token_program, &definition, &bridge, amount, &exit_e, config::DEFAULT_MAX_FEE);
        let message_bytes = call["message"].as_str().map_or(0, |s| s.len() / 2);
        let call_summary = json!({ "programs": call["programs"], "accounts": call["accounts"].as_array().map_or(0, Vec::len),
                                   "message_bytes": message_bytes, "declared": call["declared"], "fee_payer": call["fee_payer"] });
        // When nothing can be proposed (e.g. a vault whose `release` is "never"), skip LEZ config
        // reads and block scanning and just return the built call to show it.
        if plan["exits_possible"] != true {
            return Ok(json!({ "proposed": false, "plan": plan_id, "piece": pos, "call": call_summary, "blocked": plan["blocked"] }));
        }
        // Native pre-checks against the on-chain bridge Config (no developer CLI):
        // burns not frozen globally or for this token, and amount is a registered denomination.
        let rpc = self.lez_read_rpc(&d)?;
        let cfg = crate::lez::bridge_config(rpc.as_ref(), &bridge)
            .map_err(|e| format!("Could not read the bridge's on-chain config: {e}; nothing was proposed."))?
            .ok_or_else(|| "There is no bridge Config on this network (it may have been reset); nothing was proposed.".to_owned())?;
        Self::check_burn_config(&cfg, &definition, &symbol, amount)?;
        // Fail closed before proposing: sync the deployment's LEZ block cache to the tip again
        // and refuse if this piece's E appears in any cached block.
        let cache = match self.sync_lez_blocks(&d) {
            Ok(crate::lez_blocks::SyncOutcome::Done(c)) => c,
            Ok(crate::lez_blocks::SyncOutcome::Reading(progress)) => {
                return Ok(json!({
                    "reading": progress.to_json(),
                    "message": progress.message(),
                }));
            }
            Err(e) => return Err(format!("Could not read the bridge's Logos blocks to check whether this exit was already burned: {e}; nothing was proposed.")),
        };
        if let Some(block) = cache.find_commitment(&exit_e) {
            plan["pieces"][pos]["burned"] = Value::from(true);
            plan["pieces"][pos]["burn_block"] = Value::from(block);
            self.store().put_redeem(plan.clone())?;
            return Err(format!("Refused: this exit commitment was already burned (block {block}); the same exit commitment burned twice could be released only once; nothing was proposed."));
        }
        let next_key_index = p["key_index"]
            .as_u64()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| "saved redemption piece key index overflowed; check positions.json".to_owned())?;
        let key = p["index_key"].as_str().unwrap_or_default().to_owned();
        // Persist BOTH the piece's unanswered marker AND the advanced exit_next BEFORE proposing so
        // a crash mid-call or a NoAnswer can never propose this piece again or reuse its index.
        plan["pieces"][pos]["request"] = Value::from("unanswered");
        plan["pieces"][pos]["unanswered_at"] = Value::from(now_ms());
        self.store().put_redeem(plan.clone())?;
        let mut st = self.wstate()?;
        let prev_exit_next = st["exit_next"][&key].clone();
        if st["exit_next"][&key].as_u64().unwrap_or(0) < next_key_index {
            st["exit_next"][&key] = Value::from(next_key_index);
            self.put_wstate(&st)?;
        }
        let summary = format!("Redeem {} {} to {} (piece {} of {})", p["denom_text"].as_str().unwrap_or(""), symbol, plan["eth_to"].as_str().unwrap_or(""), pos + 1, plan["pieces"].as_array().map_or(0, Vec::len));
        let r = match wallet::names_try("propose_private_call", json!([wallet::private_written(p["from"].as_str().unwrap_or_default()), call.to_string(), summary])) {
            Ok(r) => r,
            Err(wallet::Fail::NoAnswer) => {
                // Already recorded on disk (request="unanswered" and exit_next advanced) before
                // the call: this piece is never proposed again and its index is never reused.
                return Err("Your Names Wallet didn't answer in time, so this burn may be waiting in the Names app: reject it in the Names app, then make a new redemption plan for it. This app can't follow it and won't propose this piece again (that could burn twice).".to_owned());
            }
            Err(f) => {
                // Definitively not taken by the wallet (busy / unreachable / refused): revert pre-write.
                plan["pieces"][pos]["request"] = Value::Null;
                if let Some(o) = plan["pieces"][pos].as_object_mut() {
                    o.remove("unanswered_at");
                }
                let _ = self.store().put_redeem(plan.clone());
                if let Ok(mut st) = self.wstate() {
                    if prev_exit_next.is_null() {
                        if let Some(m) = st["exit_next"].as_object_mut() {
                            m.remove(&key);
                        }
                    } else {
                        st["exit_next"][&key] = prev_exit_next;
                    }
                    let _ = self.put_wstate(&st);
                }
                return Err(f.text());
            }
        };
        plan["pieces"][pos]["request"] = r["request"].clone();
        if let Some(o) = plan["pieces"][pos].as_object_mut() {
            o.remove("unanswered_at");
        }
        self.store().put_redeem(plan.clone())?;
        let mut job = self.new_wallet_job("redeem", plan_id, &r, json!({ "plan": plan_id, "piece": pos, "symbol": plan["symbol"], "amount_text": p["denom_text"] }))?;
        job["call"] = call_summary;
        Ok(job)
    }

    // ── Recovery ────────────────────────────────────────────────────────

    /// Deposits of `account` found again from the wallet's values alone: every registered token
    /// and denomination, batches of 64 `RFP022/deposit` values matched against the vault's
    /// `Deposit` events, until `gap` unused indexes follow the last used one. Found deposits are
    /// added to this computer's list (index only).
    pub(crate) fn names_recover(&mut self, account: &str, gap: u64) -> Result<Value, String> {
        let (acct, written, kind) = match self.receive_account(account)? {
            Ok(x) => x,
            Err(needs) => return Ok(needs),
        };
        let v = util::lez_account(&acct)?;
        let d = self.deployment().clone();
        let cfg = hex32(&d.cfg_id)?;
        let (events, finalized) = match self.read_events_for(&d, self.log_budget())? {
            crate::VaultEvents::Done { events, finalized, .. } => (events, finalized),
            crate::VaultEvents::Reading { progress, .. } => {
                return Ok(json!({
                    "account": acct, "gap_limit": gap, "scheme": "names-app:lez_bridge",
                    "reading": progress.to_json(), "message": progress.message(),
                    "found": [], "scanned": [], "wallet_calls": 0,
                }));
            }
        };
        // Removed receives the vault now shows deposited come back first; what stays removed (claimed)
        // isn't made a row again.
        self.restore_removed_receives(&d, &events)?;
        let removed: Vec<String> = self.store().load()?["removed_deposits"].as_array().into_iter().flatten().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect();
        let reg = self.registry_now()?;
        let anchor = reg["attestation"]["anchor_block"].as_u64();
        let has_attest = !d.attest_program.is_empty();
        let mut found = Vec::new();
        let mut calls = 0u64;
        let mut scanned = Vec::new();
        for t in &d.tokens {
            let Some(row) = reg["tokens"].as_array().and_then(|l| l.iter().find(|r| r["symbol"] == t.symbol.as_str()).cloned()) else { continue };
            let denoms: Vec<u128> = row["denoms"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect();
            for (di, denom) in denoms.iter().enumerate() {
                let ctx = wallet::deposit_context(&cfg, &t.eth_token, *denom);
                let (mut first, mut last): (u64, Option<u64>) = (0, None);
                loop {
                    let batch = match wallet::app_secret(&written, wallet::SCOPE_DEPOSIT, &ctx, wallet::TAG_DEPOSIT, first, wallet::BATCH)? {
                        Values::Pending(req) => return Self::secret_needs(&req, wallet::SCOPE_DEPOSIT),
                        Values::Granted(b) => b,
                    };
                    calls += 1;
                    for (o, k) in batch.iter().enumerate() {
                        let c = wallet::deposit_commitment(k, &v, &t.eth_token, *denom, &cfg);
                        if let Some(e) = events.iter().find(|e| e.commitment == c && e.token == t.eth_token && e.denom_index == di as u32) {
                            let index = first.checked_add(o as u64).ok_or_else(|| "deposit key index overflowed".to_owned())?;
                            last = Some(index);
                            let nf = (hex0x(&crate::relayed::claim_nullifier(k, &v, &t.eth_token, *denom)), hex0x(&crate::relayed::claim_nullifier_pre_fix(k)));
                            found.push((t.clone(), di, *denom, index, hex0x(&c), e.clone(), nf));
                        }
                    }
                    let Some(next_first) = first.checked_add(wallet::BATCH) else {
                        break;
                    };
                    if last.map_or(next_first < gap, |l| l.saturating_add(gap) >= next_first) {
                        first = next_first;
                        continue;
                    }
                    break;
                }
                scanned.push(json!({ "symbol": t.symbol, "denom": denom.to_string(), "to_index": first.saturating_add(wallet::BATCH) }));
            }
        }
        // Which of them were claimed comes from the bridge's LEZ blocks, read whole and searched here.
        let claims_checked = matches!(self.sync_lez_blocks(&d), Ok(crate::lez_blocks::SyncOutcome::Done(_)));
        let store = self.store();
        let mut out = Vec::new();
        let mut checked_ids = std::collections::HashSet::new();
        for (t, di, denom, index, c, e, nf) in found {
            let id = store::deposit_id(&c);
            checked_ids.insert(id.clone());
            if removed.contains(&id) {
                continue;
            }
            let mut rec = store.find_deposit(&id)?.unwrap_or_else(|| {
                let mut x = store::new_deposit(&eth::addr_hex(&t.eth_token), &t.symbol, di as u32, denom, &acct, kind, &c, "", "recovered");
                if let Some(o) = x.as_object_mut() {
                    o.remove("secret");
                }
                x
            });
            rec["key_index"] = Value::from(index);
            rec["derivation"] = Value::from("names-app");
            rec["nullifier"] = Value::from(nf.0);
            rec["nullifier_pre_fix"] = Value::from(nf.1);
            // Found in this deployment's vault: what `receive_request` rebuilds the code from (kept
            // only where the deposit has none, e.g. one made by an older build).
            if rec.get("vault").is_none() {
                rec["chain_id"] = Value::from(d.chain_id);
                rec["vault"] = Value::from(eth::addr_hex(&d.vault));
                rec["deployment"] = Value::from(d.name.clone());
            }
            self.recheck_claimed_nullifier(&mut rec, &d);
            store.put_deposit(rec.clone())?;
            let mut shown = public_view(&rec);
            shown["denom_text"] = Value::from(format_amount(denom, t.decimals));
            shown["leaf_index"] = Value::from(e.leaf_index);
            shown["block"] = Value::from(e.block);
            let now_s = crate::delay::now_s();
            let claim_after = rec["claim_after"].as_u64().filter(|&t| t > 0);
            let claim_early_override = rec["claim_early"] == true;
            let stage = if rec["claimed"] == true {
                "claimed"
            } else if has_attest && anchor.is_some_and(|a| e.block <= a) {
                if claim_early_override || claim_after.is_some_and(|t| now_s >= t) {
                    "claimable"
                } else {
                    "waiting"
                }
            } else if e.block <= finalized.number {
                "finalized"
            } else {
                "included"
            };
            shown["stage"] = Value::from(stage);
            out.push(shown);
        }
        // Also check any other stored deposit of `acct` (e.g. imported) against its LEZ claim
        // nullifier so previously claimed deposits are marked claimed and false flags are cleared.
        let existing = store.load()?["deposits"].as_array().cloned().unwrap_or_default();
        for mut rec in existing {
            let rid = rec["id"].as_str().unwrap_or_default();
            if rec["account"] == acct.as_str() && !checked_ids.contains(rid) {
                let rec_dep = self.deposit_deployment(&rec).unwrap_or_else(|_| d.clone());
                if self.recheck_claimed_nullifier(&mut rec, &rec_dep) {
                    store.put_deposit(rec)?;
                }
            }
        }
        Ok(json!({
            "account": acct, "gap_limit": gap, "scheme": "names-app:lez_bridge", "found": out, "scanned": scanned, "wallet_calls": calls,
            "claims_checked": claims_checked,
            "seed_recovery": { "available": true, "reason": "Deposits are found again from your Names Wallet's values (restored with its recovery phrase) and the vault's public events; whether each is claimed shows when you open its claim." },
            "exits": {
                "available": true,
                "method": "recover_exits",
                "reason": "Unredeemed burns are recovered with recover_exits(account, eth_dests, gap_limit): give the Ethereum withdrawal address(es) you sent back to (1 to 8), because nothing on chain names the recipient."
            },
        }))
    }

    /// Recovers unredeemed burns of `account` in Names Wallet mode from `RFP022/exit` values and
    /// the supplied Ethereum withdrawal addresses (`1..=8`), scanning Ethereum vault exit leaves
    /// and LEZ bridge blocks across gap rounds of 64.
    pub(crate) fn names_recover_exits(&mut self, account: &str, eth_dests: &[[u8; 20]], gap: u64) -> Result<Value, String> {
        let (acct, written, kind) = match self.receive_account(account)? {
            Ok(x) => x,
            Err(needs) => return Ok(needs),
        };
        let d = self.deployment().clone();
        let cfg = hex32(&d.cfg_id)?;
        let dest_strings: Vec<String> = eth_dests.iter().map(util::checksum_address).collect();

        // LEZ pass setup: sync the deployment's LEZ block cache up to tip, answering "reading"
        // while it catches up (never using `lez::scan_blocks` or `sb_seen`). If LEZ cannot be
        // read, continue with the Ethereum pass and include a plain note instead of failing.
        let (block_cache, lez_unreadable_note) = match self.sync_lez_blocks(&d) {
            Ok(crate::lez_blocks::SyncOutcome::Done(c)) => (Some(c), None),
            Ok(crate::lez_blocks::SyncOutcome::Reading(progress)) => {
                return Ok(json!({
                    "account": acct,
                    "account_kind": kind,
                    "eth_dests": dest_strings,
                    "gap_limit": gap,
                    "scheme": "names-app:lez_bridge",
                    "reading": progress.to_json(),
                    "message": progress.message(),
                    "found": [],
                    "added": 0,
                    "repaired": [],
                    "paid_dropped": 0,
                    "note": Value::Null,
                    "notes": [],
                    "scanned": {
                        "eth_exit_leaves": 0,
                        "lez_blocks": {
                            "from": crate::lez_blocks::genesis_block(&d),
                            "to": progress.next_block.saturating_sub(1),
                            "tip": progress.target_block,
                        },
                        "combinations": [],
                    },
                    "wallet_calls": 0,
                    "limits": exit_recovery_limits(),
                }));
            }
            Err(e) => (
                None,
                Some(format!(
                    "Logos could not be read ({e}), so only Ethereum vault updates were checked; burns not yet recorded on Ethereum may be missing. New exit key indexes were not saved because Logos could not be read; run recovery again once Logos answers to save them."
                )),
            ),
        };
        let lez_unreadable = lez_unreadable_note.is_some();

        let reg = self.registry_now()?;
        let mut notes: Vec<String> = Vec::new();
        if let Some(n) = lez_unreadable_note {
            notes.push(n);
        }
        let partial_no_vault = reg["partial"] == true && reg["vault"].is_null();
        // Approval check first: probe the first candidate (fee 0) before reading Ethereum menu
        // history logs so a call ending in the "approve RFP022/exit" prompt makes no history read.
        let first_ctx = first_exit_candidate_ctx(&d, &cfg, &reg, eth_dests);
        let mut prefetched_first_batch = match &first_ctx {
            Some(ctx0) => match wallet::app_secret(&written, wallet::SCOPE_EXIT, ctx0, wallet::TAG_EXIT, 0, wallet::BATCH)? {
                Values::Pending(req) => return Self::secret_needs_exit(&req),
                Values::Granted(b) => Some(b),
            },
            None => None,
        };
        let menu_history = if first_ctx.is_some() {
            match self.relay_fee_menu_history(&d) {
                Ok(h) => Some(h),
                Err(e) => {
                    let msg = if partial_no_vault {
                        format!(
                            "Exits made under an earlier relay-fee menu were not tried because the vault's relay-fee menu history could not be read ({e})."
                        )
                    } else {
                        format!(
                            "Exits made under an earlier relay-fee menu were not tried because the vault's relay-fee menu history could not be read ({e}); only the current relay-fee menu and fee 0 (self-relay) were tried."
                        )
                    };
                    notes.push(msg);
                    None
                }
            }
        } else {
            None
        };
        if partial_no_vault {
            let why = reg["problems"]
                .as_array()
                .and_then(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .find(|s| {
                            let low = s.to_ascii_lowercase();
                            low.contains("vault") || low.contains("ethereum")
                        })
                        .or_else(|| arr.first().and_then(Value::as_str))
                })
                .or_else(|| reg["status_note"].as_str());
            let (with_logs, without_logs) =
                partition_scanned_tokens_by_history_fees(&d, &reg, menu_history.as_ref());
            let why_clean = why.filter(|w| !w.is_empty());
            let msg = match (why_clean, with_logs.is_empty(), without_logs.is_empty()) {
                (Some(w), true, _) => format!(
                    "Only fee 0 (self-relay) was tried because the Ethereum vault's relay-fee menu could not be read ({w})."
                ),
                (None, true, _) => "Only fee 0 (self-relay) was tried because the registry is partial and the Ethereum vault's relay-fee menu could not be read.".to_owned(),
                (Some(w), false, true) => format!(
                    "The Ethereum vault's current relay-fee menu could not be read directly ({w}); fee 0 (self-relay) and relay-fee menus from vault logs were tried for {}.",
                    with_logs.join(", ")
                ),
                (None, false, true) => format!(
                    "The Ethereum vault's current relay-fee menu could not be read directly; fee 0 (self-relay) and relay-fee menus from vault logs were tried for {}.",
                    with_logs.join(", ")
                ),
                (Some(w), false, false) => format!(
                    "The Ethereum vault's current relay-fee menu could not be read directly ({w}); fee 0 (self-relay) and relay-fee menus from vault logs were tried for {}, while only fee 0 (self-relay) was tried for {}.",
                    with_logs.join(", "),
                    without_logs.join(", ")
                ),
                (None, false, false) => format!(
                    "The Ethereum vault's current relay-fee menu could not be read directly; fee 0 (self-relay) and relay-fee menus from vault logs were tried for {}, while only fee 0 (self-relay) was tried for {}.",
                    with_logs.join(", "),
                    without_logs.join(", ")
                ),
            };
            notes.push(msg);
        }
        if !partial_no_vault {
            if let Some(ref h) = menu_history {
                let incomplete_tokens = incomplete_menu_history_tokens(&d, &reg, h);
                if !incomplete_tokens.is_empty() {
                    notes.push(format!(
                        "Exits made under an earlier relay-fee menu may not have been tried for {} because the Ethereum RPC's log history looks incomplete.",
                        incomplete_tokens.join(", ")
                    ));
                }
            }
        }
        let (specs, earlier_skipped) = build_exit_candidate_specs(
            &d,
            &cfg,
            &reg,
            menu_history.as_ref(),
            eth_dests,
            partial_no_vault,
        );
        if earlier_skipped > 0 {
            let skipped_text = if earlier_skipped == 1 {
                "1 older value was skipped".to_owned()
            } else {
                format!("{earlier_skipped} older values were skipped")
            };
            notes.push(format!(
                "More than {MAX_EARLIER_MENU_FEES} distinct earlier relay-fee values were found in vault history; only the {MAX_EARLIER_MENU_FEES} newest earlier values per token and denomination were tried ({skipped_text})."
            ));
        }
        let mut eth_leaf_map: Option<std::collections::HashMap<[u8; 32], u64>> = None;
        let mut eth_leaves_count = 0u64;

        struct SpecProgress {
            spec: ExitCandidateSpec,
            next_first: u64,
            last_used: Option<u64>,
            done: bool,
        }
        struct RoundCandidate {
            spec_idx: usize,
            key_index: u64,
            e: [u8; 32],
            nf: [u8; 32],
            leaf: [u8; 32],
        }
        struct MatchedExit {
            spec_idx: usize,
            key_index: u64,
            e: [u8; 32],
            nf: [u8; 32],
            eth_leaf_index: Option<u64>,
            lez_block: Option<u64>,
        }

        let mut progress: Vec<SpecProgress> = specs
            .into_iter()
            .map(|spec| SpecProgress {
                spec,
                next_first: 0,
                last_used: None,
                done: false,
            })
            .collect();
        let mut calls = 0u64;
        let mut matched: Vec<MatchedExit> = Vec::new();

        while progress.iter().any(|p| !p.done) {
            let mut round_candidates: Vec<RoundCandidate> = Vec::new();
            let mut round_commitments: Vec<[u8; 32]> = Vec::new();
            for (spec_idx, p) in progress.iter().enumerate() {
                if p.done {
                    continue;
                }
                let batch = if let Some(b) = take_prefetched_first_batch(
                    &mut prefetched_first_batch,
                    first_ctx.as_deref(),
                    &p.spec.ctx,
                    p.next_first,
                ) {
                    b
                } else {
                    match wallet::app_secret(&written, wallet::SCOPE_EXIT, &p.spec.ctx, wallet::TAG_EXIT, p.next_first, wallet::BATCH)? {
                        Values::Pending(req) => return Self::secret_needs_exit(&req),
                        Values::Granted(b) => b,
                    }
                };
                calls += 1;
                if eth_leaf_map.is_none() {
                    let (_, leaves) = self.sb_updates_typed(&d).map_err(|e| e.message)?;
                    eth_leaves_count = leaves.len() as u64;
                    let map: std::collections::HashMap<[u8; 32], u64> = leaves
                        .into_iter()
                        .enumerate()
                        .map(|(idx, leaf)| (leaf, idx as u64))
                        .collect();
                    eth_leaf_map = Some(map);
                }
                for (o, k) in batch.iter().enumerate() {
                    let key_index = p
                        .next_first
                        .checked_add(o as u64)
                        .ok_or_else(|| "exit key index overflowed".to_owned())?;
                    let e = wallet::exit_commitment(k, &p.spec.recipient, &p.spec.token.eth_token, p.spec.denom, p.spec.fee, &cfg);
                    let nf = wallet::release_nullifier(k);
                    let leaf = crate::sendback::exit_leaf(&cfg, &p.spec.token.eth_token, p.spec.denom, &e);
                    round_commitments.push(e);
                    round_candidates.push(RoundCandidate { spec_idx, key_index, e, nf, leaf });
                }
            }
            let lez_hits = block_cache
                .as_ref()
                .map(|c| c.find_commitments(&round_commitments))
                .unwrap_or_default();
            let leaf_map = eth_leaf_map.as_ref();
            for cand in round_candidates {
                let eth_leaf_index = leaf_map.and_then(|m| m.get(&cand.leaf).copied());
                let lez_block = lez_hits.get(&cand.e).copied();
                if eth_leaf_index.is_some() || lez_block.is_some() {
                    let sp = &mut progress[cand.spec_idx];
                    sp.last_used = Some(sp.last_used.map_or(cand.key_index, |l| l.max(cand.key_index)));
                    matched.push(MatchedExit {
                        spec_idx: cand.spec_idx,
                        key_index: cand.key_index,
                        e: cand.e,
                        nf: cand.nf,
                        eth_leaf_index,
                        lez_block,
                    });
                }
            }
            for p in &mut progress {
                if p.done {
                    continue;
                }
                let Some(next_first) = p.next_first.checked_add(wallet::BATCH) else {
                    p.done = true;
                    continue;
                };
                p.next_first = next_first;
                let keep_going = p.last_used.map_or(next_first < gap, |l| l.saturating_add(gap) >= next_first);
                if !keep_going {
                    p.done = true;
                }
            }
        }
        if eth_leaf_map.is_none() {
            let (_, leaves) = self.sb_updates_typed(&d).map_err(|e| e.message)?;
            eth_leaves_count = leaves.len() as u64;
        }

        let released = if matched.iter().any(|m| m.eth_leaf_index.is_some()) { self.released_all(&d)? } else { Default::default() };

        // Load existing stored positions and collect every exit commitment across `send_backs` and
        // `redeems` so running twice never duplicates or overwrites a stored record (except the
        // targeted repairs below: a wrong "reverted" send-back, an "unanswered" redeem piece, or
        // missing compare words on a recovered send-back).
        const REPAIRED_REVERTED_SEND_BACK_NOTE: &str =
            "this send-back was shown as reverted; its burn did apply";
        const REPAIRED_UNANSWERED_REDEEM_NOTE: &str =
            "this redeem piece had no wallet answer; its burn was found in a Logos block";
        const REPAIRED_MISSING_WORDS_NOTE: &str =
            "compare words filled in from the relay-fee menu history";

        #[derive(Clone)]
        enum ExistingExit {
            SendBack { idx: usize, id: String, stage: String },
            RedeemPiece { plan_idx: usize, piece_idx: usize, id: String, stage: String },
        }

        let store = self.store();
        let mut all = store.load()?;
        if !all["send_backs"].is_array() {
            all["send_backs"] = json!([]);
        }
        if !all["redeems"].is_array() {
            all["redeems"] = json!([]);
        }
        let mut existing_by_e: std::collections::HashMap<String, ExistingExit> = std::collections::HashMap::new();
        for (idx, sb) in all["send_backs"].as_array().unwrap().iter().enumerate() {
            if let Some(ec) = sb["exit_commitment"].as_str() {
                existing_by_e.insert(
                    ec.to_ascii_lowercase(),
                    ExistingExit::SendBack {
                        idx,
                        id: sb["id"].as_str().unwrap_or_default().to_owned(),
                        stage: sb["stage"].as_str().unwrap_or("planned").to_owned(),
                    },
                );
            }
        }
        for (plan_idx, plan) in all["redeems"].as_array().unwrap().iter().enumerate() {
            let pid = plan["id"].as_str().unwrap_or_default();
            if let Some(pieces) = plan["pieces"].as_array() {
                for (piece_idx, p) in pieces.iter().enumerate() {
                    if let Some(ec) = p["exit_commitment"].as_str() {
                        let pstage = if p["burned"] == true {
                            "burned"
                        } else if p["request"] == "unanswered" {
                            "unanswered"
                        } else {
                            "planned"
                        };
                        existing_by_e.insert(
                            ec.to_ascii_lowercase(),
                            ExistingExit::RedeemPiece {
                                plan_idx,
                                piece_idx,
                                id: format!("{pid}-{piece_idx}"),
                                stage: pstage.to_owned(),
                            },
                        );
                    }
                }
            }
        }

        let check_burn_tx_applied = |tx: &str| -> bool {
            matches!(
                self.lez_rpc_for(&d)
                    .ok()
                    .and_then(|rpc| crate::lez::tx_receipt_cached(rpc.as_ref(), tx).ok()),
                Some((crate::lez::TxReceipt::Applied, _))
            )
        };
        let lookup_burn_tx_block = |tx: &str| -> Option<u64> {
            self.lez_rpc_for(&d)
                .ok()
                .and_then(|rpc| crate::lez::tx_block(rpc.as_ref(), tx).ok())
                .flatten()
        };

        // Ethereum paid check + rebuild unredeemed send-backs (Public/) or redeem pieces (Private/),
        // plus targeted repair of wrongly-"reverted" send-backs and "unanswered" redeem pieces.
        let exits_possible = reg["vault"]["exits_possible"] == true;
        let mut paid_dropped = 0u64;
        let mut added = 0u64;
        let mut notes_refreshed = false;
        let mut repaired_out: Vec<Value> = Vec::new();
        let mut found_out = Vec::new();
        let mut handled_e: std::collections::HashSet<String> = std::collections::HashSet::new();
        for m in &matched {
            let e_0x = hex0x(&m.e);
            let e_key = e_0x.to_ascii_lowercase();
            let is_stored_reverted_sb = matches!(
                existing_by_e.get(&e_key),
                Some(ExistingExit::SendBack { stage, .. }) if stage == "reverted"
            );
            if m.eth_leaf_index.is_some() && !is_stored_reverted_sb && released.contains_key(&hex0x(&m.nf)) {
                paid_dropped += 1;
                continue;
            }
            handled_e.insert(e_key.clone());
            let spec = &progress[m.spec_idx].spec;
            let e_hex = util::to_hex(&m.e);
            let addr = util::checksum_address(&spec.recipient);
            let denom_text = format_amount(spec.denom, spec.token.decimals);
            let source = match (m.eth_leaf_index.is_some(), m.lez_block.is_some()) {
                (true, true) => "vault_and_lez",
                (true, false) => "vault",
                (false, true) => "lez",
                (false, false) => "unknown",
            };

            let (id, out_kind, stage, out_burn_block, was_added, was_repaired, repair_note): (
                String,
                String,
                String,
                Value,
                bool,
                bool,
                Option<String>,
            ) = if let Some(existing) = existing_by_e.get(&e_key).cloned() {
                match existing {
                    ExistingExit::SendBack { idx, id: existing_id, stage: existing_stage } => {
                        let (out_stage, bb, reverted_repaired) = if existing_stage == "reverted" {
                            let in_vault = m.eth_leaf_index.is_some();
                            let burn_tx = all["send_backs"][idx]["burn_tx"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            let receipt_ok = !in_vault && burn_tx.as_deref().is_some_and(check_burn_tx_applied);
                            if in_vault || receipt_ok {
                                let sb = &mut all["send_backs"][idx];
                                sb["stage"] = json!("burned");
                                sb["burn_check_vault"] = Value::Null;
                                if let Some(b) = m.lez_block {
                                    sb["burn_block"] = json!(b);
                                    if sb["scanned_to"].as_u64().is_none_or(|s| s < b) {
                                        sb["scanned_to"] = json!(b);
                                    }
                                } else if sb["burn_block"].is_null() {
                                    if let Some(b) = burn_tx.as_deref().and_then(lookup_burn_tx_block) {
                                        sb["burn_block"] = json!(b);
                                        if sb["scanned_to"].as_u64().is_none_or(|s| s < b) {
                                            sb["scanned_to"] = json!(b);
                                        }
                                    }
                                }
                                let bb = sb["burn_block"].clone();
                                existing_by_e.insert(
                                    e_key.clone(),
                                    ExistingExit::SendBack {
                                        idx,
                                        id: existing_id.clone(),
                                        stage: "burned".to_owned(),
                                    },
                                );
                                repaired_out.push(json!({
                                    "id": existing_id,
                                    "kind": "send_back",
                                    "from_stage": "reverted",
                                    "stage": "burned",
                                    "burn_block": bb,
                                    "note": REPAIRED_REVERTED_SEND_BACK_NOTE,
                                }));
                                ("burned".to_owned(), bb, true)
                            } else {
                                let bb = all["send_backs"][idx]["burn_block"].clone();
                                (existing_stage, bb, false)
                            }
                        } else {
                            let bb = m.lez_block.map(Value::from).unwrap_or_else(|| all["send_backs"][idx]["burn_block"].clone());
                            (existing_stage, bb, false)
                        };
                        let mut words_repaired = false;
                        {
                            let sb = &mut all["send_backs"][idx];
                            if sb["source"] == "recovered" && sb["words_text"].is_null() {
                                if let Some(choice) = spec.words_fee_choice {
                                    let w = crate::withdraw::WithdrawTo {
                                        chain_id: d.chain_id,
                                        vault: d.vault,
                                        recipient: spec.recipient,
                                        fee_choice: choice,
                                    };
                                    sb["words_text"] = json!(crate::compare::words_text(&w.digest()));
                                    sb["words_note"] = Value::Null;
                                    if sb["fee_choice"].is_null() {
                                        sb["fee_choice"] = json!(spec.fee_choice);
                                        sb["fee_from"] = json!(spec.fee_from);
                                    }
                                    words_repaired = true;
                                } else if spec.menu_read && spec.history_complete {
                                    let new_note = json!(spec.words_note.unwrap_or(WORDS_NOTE_HISTORY_UNREAD));
                                    if sb["words_note"] != new_note {
                                        sb["words_note"] = new_note;
                                        notes_refreshed = true;
                                    }
                                }
                            }
                        }
                        if words_repaired {
                            repaired_out.push(json!({
                                "id": existing_id,
                                "kind": "send_back",
                                "from_stage": out_stage,
                                "stage": out_stage,
                                "burn_block": bb,
                                "note": REPAIRED_MISSING_WORDS_NOTE,
                            }));
                        }
                        let (was_repaired, repair_note) = match (reverted_repaired, words_repaired) {
                            (true, true) => (
                                true,
                                Some(format!(
                                    "{REPAIRED_REVERTED_SEND_BACK_NOTE}; {REPAIRED_MISSING_WORDS_NOTE}"
                                )),
                            ),
                            (true, false) => (true, Some(REPAIRED_REVERTED_SEND_BACK_NOTE.to_owned())),
                            (false, true) => (true, Some(REPAIRED_MISSING_WORDS_NOTE.to_owned())),
                            (false, false) => (false, None),
                        };
                        (existing_id, "send_back".to_owned(), out_stage, bb, false, was_repaired, repair_note)
                    }
                    ExistingExit::RedeemPiece { plan_idx, piece_idx, id: existing_id, stage: existing_stage } => {
                        if existing_stage == "unanswered" {
                            if let Some(b) = m.lez_block {
                                let p = &mut all["redeems"][plan_idx]["pieces"][piece_idx];
                                p["burned"] = json!(true);
                                p["burn_block"] = json!(b);
                                existing_by_e.insert(
                                    e_key.clone(),
                                    ExistingExit::RedeemPiece {
                                        plan_idx,
                                        piece_idx,
                                        id: existing_id.clone(),
                                        stage: "burned".to_owned(),
                                    },
                                );
                                repaired_out.push(json!({
                                    "id": existing_id,
                                    "kind": "redeem",
                                    "from_stage": "unanswered",
                                    "stage": "burned",
                                    "burn_block": b,
                                    "note": REPAIRED_UNANSWERED_REDEEM_NOTE,
                                }));
                                (
                                    existing_id,
                                    "redeem".to_owned(),
                                    "burned".to_owned(),
                                    json!(b),
                                    false,
                                    true,
                                    Some(REPAIRED_UNANSWERED_REDEEM_NOTE.to_owned()),
                                )
                            } else {
                                let bb = all["redeems"][plan_idx]["pieces"][piece_idx]["burn_block"].clone();
                                (existing_id, "redeem".to_owned(), existing_stage, bb, false, false, None)
                            }
                        } else {
                            let bb = m.lez_block.map(Value::from).unwrap_or_else(|| all["redeems"][plan_idx]["pieces"][piece_idx]["burn_block"].clone());
                            (existing_id, "redeem".to_owned(), existing_stage, bb, false, false, None)
                        }
                    }
                }
            } else if kind == "public" {
                let id = format!("sb-{}", &e_hex[..16]);
                let index_key = format!(
                    "sendback/{written}/{}/{}/{}/{}",
                    eth::addr_hex(&spec.token.eth_token),
                    spec.denom,
                    eth::addr_hex(&spec.recipient),
                    spec.fee
                );
                let leaf_0x = hex0x(&crate::sendback::exit_leaf(&cfg, &spec.token.eth_token, spec.denom, &m.e));
                let (words_text, words_note) = match spec.words_fee_choice {
                    Some(choice) => {
                        let w = crate::withdraw::WithdrawTo {
                            chain_id: d.chain_id,
                            vault: d.vault,
                            recipient: spec.recipient,
                            fee_choice: choice,
                        };
                        (json!(crate::compare::words_text(&w.digest())), Value::Null)
                    }
                    None => (
                        Value::Null,
                        json!(spec.words_note.unwrap_or(WORDS_NOTE_HISTORY_UNREAD)),
                    ),
                };
                let in_vault = m.eth_leaf_index.is_some();
                let stage = if in_vault { "burned" } else { "checking" };
                let burn_block_val = m.lez_block.map(Value::from).unwrap_or(Value::Null);
                let scanned_to_val = m.lez_block.map(Value::from).unwrap_or_else(|| json!(0));
                let mut rec = json!({
                    "id": id,
                    "created": now_ms(),
                    "deployment": d.name,
                    "account": written,
                    "symbol": spec.token.symbol,
                    "decimals": spec.token.decimals,
                    "eth_token": eth::addr_hex(&spec.token.eth_token),
                    "definition": spec.token.definition,
                    "denom_index": spec.denom_index,
                    "denom": spec.denom.to_string(),
                    "recipient": addr,
                    "fee_choice": spec.fee_choice,
                    "fee_from": spec.fee_from,
                    "max_relay_fee": spec.fee.to_string(),
                    "withdraw_fee": spec.withdraw_fee.to_string(),
                    "key_index": m.key_index,
                    "index_key": index_key,
                    "exit_commitment": e_0x,
                    "release_nullifier": hex0x(&m.nf),
                    "exit_leaf": leaf_0x,
                    "words_text": words_text,
                    "words_note": words_note,
                    "burn_block": burn_block_val,
                    "scanned_to": scanned_to_val,
                    "stage": stage,
                    "source": "recovered",
                });
                if !in_vault {
                    rec["burn_check_vault"] = json!(true);
                }
                let new_idx = all["send_backs"].as_array().unwrap().len();
                all["send_backs"].as_array_mut().unwrap().push(rec);
                existing_by_e.insert(
                    e_key,
                    ExistingExit::SendBack {
                        idx: new_idx,
                        id: id.clone(),
                        stage: stage.to_owned(),
                    },
                );
                added += 1;
                (id, "send_back".to_owned(), stage.to_owned(), burn_block_val, true, false, None)
            } else {
                let plan_id = format!("rdm-{}", &e_hex[..16]);
                let exit_id = format!("{plan_id}-0");
                let index_key = format!(
                    "exit/{acct}/{}/{}/{}/{}",
                    eth::addr_hex(&spec.token.eth_token),
                    spec.denom,
                    eth::addr_hex(&spec.recipient),
                    spec.fee
                );
                let receive_piece = spec.denom.saturating_sub(spec.withdraw_fee).saturating_sub(spec.fee);
                let receive_text = format_amount(receive_piece, spec.token.decimals);
                let relay_fee_text = format_amount(spec.fee, spec.token.decimals);
                let burn_block_val = m.lez_block.map(Value::from).unwrap_or(Value::Null);
                let piece = json!({
                    "denom_index": spec.denom_index,
                    "denom": spec.denom.to_string(),
                    "denom_text": denom_text,
                    "from": acct,
                    "from_kind": "private",
                    "relay_fee": spec.fee.to_string(),
                    "relay_fee_text": relay_fee_text,
                    "fee_from": spec.fee_from,
                    "withdraw_fee": spec.withdraw_fee.to_string(),
                    "receive": receive_piece.to_string(),
                    "receive_text": receive_text,
                    "exit_commitment": e_0x,
                    "release_nullifier": hex0x(&m.nf),
                    "key_index": m.key_index,
                    "index_key": index_key,
                    "burned": true,
                    "burn_block": burn_block_val,
                    "request": "recovered",
                });
                let plan = json!({
                    "id": plan_id,
                    "symbol": spec.token.symbol,
                    "eth_token": eth::addr_hex(&spec.token.eth_token),
                    "eth_to": addr,
                    "amount_text": denom_text,
                    "receive_text": receive_text,
                    "relay_fee_index": spec.fee_choice,
                    "fee_from": spec.fee_from,
                    "exits_possible": exits_possible,
                    "wallet": "names",
                    "deployment": d.name,
                    "source": "recovered",
                    "created": now_ms(),
                    "pieces": [piece],
                });
                let new_plan_idx = all["redeems"].as_array().unwrap().len();
                all["redeems"].as_array_mut().unwrap().push(plan);
                existing_by_e.insert(
                    e_key,
                    ExistingExit::RedeemPiece {
                        plan_idx: new_plan_idx,
                        piece_idx: 0,
                        id: exit_id.clone(),
                        stage: "burned".to_owned(),
                    },
                );
                added += 1;
                (exit_id, "redeem".to_owned(), "burned".to_owned(), burn_block_val, true, false, None)
            };

            found_out.push(json!({
                "id": id,
                "kind": out_kind,
                "stage": stage,
                "amount": format!("{denom_text} {}", spec.token.symbol),
                "symbol": spec.token.symbol,
                "denom": spec.denom.to_string(),
                "denom_text": denom_text,
                "recipient": addr,
                "fee_choice": spec.fee_choice,
                "fee_from": spec.fee_from,
                "max_relay_fee": spec.fee.to_string(),
                "key_index": m.key_index,
                "exit_commitment": e_0x,
                "burn_block": out_burn_block,
                "leaf_index": m.eth_leaf_index,
                "source": source,
                "added": was_added,
                "repaired": was_repaired,
                "repair_note": repair_note,
            }));
        }

        // Also check any remaining stored send-back at "reverted" for this account, deployment,
        // and scanned recipient(s) that wasn't already in `matched` (e.g. its burn_tx receipt says
        // success: true before its block is in the cache, or its leaf is in a vault update).
        let sb_len = all["send_backs"].as_array().map_or(0, Vec::len);
        for idx in 0..sb_len {
            let (ec_key, is_reverted_for_scan, leaf_idx, burn_tx) = {
                let sb = &all["send_backs"][idx];
                let ec_key = sb["exit_commitment"].as_str().unwrap_or_default().to_ascii_lowercase();
                let recip_ok = sb["recipient"]
                    .as_str()
                    .and_then(|s| util::eth_address(s).ok())
                    .is_some_and(|a| eth_dests.contains(&a));
                let ok = sb["stage"] == "reverted"
                    && sb["account"] == written.as_str()
                    && sb["deployment"] == d.name.as_str()
                    && recip_ok
                    && !ec_key.is_empty()
                    && !handled_e.contains(&ec_key);
                let leaf_idx = if ok {
                    sb["exit_leaf"]
                        .as_str()
                        .and_then(|s| hex32(s).ok())
                        .and_then(|l| eth_leaf_map.as_ref().and_then(|m| m.get(&l).copied()))
                } else {
                    None
                };
                let burn_tx = if ok {
                    sb["burn_tx"].as_str().filter(|s| !s.is_empty()).map(str::to_owned)
                } else {
                    None
                };
                (ec_key, ok, leaf_idx, burn_tx)
            };
            if !is_reverted_for_scan {
                continue;
            }
            let in_vault = leaf_idx.is_some();
            let receipt_ok = !in_vault && burn_tx.as_deref().is_some_and(check_burn_tx_applied);
            if !(in_vault || receipt_ok) {
                continue;
            }
            handled_e.insert(ec_key);
            let sb = &mut all["send_backs"][idx];
            sb["stage"] = json!("burned");
            sb["burn_check_vault"] = Value::Null;
            if sb["burn_block"].is_null() {
                if let Some(b) = burn_tx.as_deref().and_then(lookup_burn_tx_block) {
                    sb["burn_block"] = json!(b);
                    if sb["scanned_to"].as_u64().is_none_or(|s| s < b) {
                        sb["scanned_to"] = json!(b);
                    }
                }
            }
            let id = sb["id"].as_str().unwrap_or_default().to_owned();
            let sym = sb["symbol"].as_str().unwrap_or_default().to_owned();
            let dec = sb["decimals"].as_u64().unwrap_or(18) as u8;
            let denom_str = sb["denom"].as_str().unwrap_or("0").to_owned();
            let denom_text = format_amount(units(&denom_str).unwrap_or(0), dec);
            let bb = sb["burn_block"].clone();
            repaired_out.push(json!({
                "id": id,
                "kind": "send_back",
                "from_stage": "reverted",
                "stage": "burned",
                "burn_block": bb,
                "note": REPAIRED_REVERTED_SEND_BACK_NOTE,
            }));
            found_out.push(json!({
                "id": id,
                "kind": "send_back",
                "stage": "burned",
                "amount": format!("{denom_text} {sym}"),
                "symbol": sym,
                "denom": denom_str,
                "denom_text": denom_text,
                "recipient": sb["recipient"],
                "fee_choice": sb["fee_choice"],
                "fee_from": sb.get("fee_from").cloned().unwrap_or(Value::Null),
                "max_relay_fee": sb["max_relay_fee"],
                "key_index": sb["key_index"],
                "exit_commitment": sb["exit_commitment"],
                "burn_block": bb,
                "leaf_index": leaf_idx,
                "source": if in_vault { "vault" } else { "lez" },
                "added": false,
                "repaired": true,
                "repair_note": REPAIRED_REVERTED_SEND_BACK_NOTE,
            }));
        }

        if added > 0 || !repaired_out.is_empty() || notes_refreshed {
            store.save(&all)?;
        }

        // Raise `exit_next` past the highest matched index (including paid/already-stored matches)
        // under BOTH key formats (`sendback/…` and `exit/…`) so no used index is ever reused.
        // When LEZ could not be read (`lez_unreadable`), only raise keys that already exist in
        // `st["exit_next"]`, never add a new one: creating a key from vault findings alone would
        // turn off `send_back_plan`'s "LEZ has burns Ethereum hasn't recorded" refusal and could
        // reuse the index of an unrecorded LEZ burn.
        let mut st = self.wstate()?;
        let mut wstate_changed = false;
        for p in &progress {
            if let Some(max_idx) = p.last_used {
                let want_next = max_idx
                    .checked_add(1)
                    .ok_or_else(|| "exit key index overflowed".to_owned())?;
                let sb_key = format!(
                    "sendback/{written}/{}/{}/{}/{}",
                    eth::addr_hex(&p.spec.token.eth_token),
                    p.spec.denom,
                    eth::addr_hex(&p.spec.recipient),
                    p.spec.fee
                );
                let rdm_key = format!(
                    "exit/{acct}/{}/{}/{}/{}",
                    eth::addr_hex(&p.spec.token.eth_token),
                    p.spec.denom,
                    eth::addr_hex(&p.spec.recipient),
                    p.spec.fee
                );
                for key in [&sb_key, &rdm_key] {
                    let existing = st["exit_next"].get(key).and_then(Value::as_u64);
                    if lez_unreadable {
                        if let Some(cur) = existing {
                            if cur < want_next {
                                st["exit_next"][key] = Value::from(want_next);
                                wstate_changed = true;
                            }
                        }
                    } else if existing.unwrap_or(0) < want_next {
                        st["exit_next"][key] = Value::from(want_next);
                        wstate_changed = true;
                    }
                }
            }
        }
        if wstate_changed {
            self.put_wstate(&st)?;
        }

        let scanned_combos: Vec<Value> = progress
            .iter()
            .map(|p| {
                json!({
                    "symbol": p.spec.token.symbol,
                    "denom": p.spec.denom.to_string(),
                    "denom_text": format_amount(p.spec.denom, p.spec.token.decimals),
                    "recipient": util::checksum_address(&p.spec.recipient),
                    "fee_choice": p.spec.fee_choice,
                    "fee_from": p.spec.fee_from,
                    "max_relay_fee": p.spec.fee.to_string(),
                    "to_index": p.next_first,
                })
            })
            .collect();

        let lez_blocks_json = match &block_cache {
            Some(c) => json!({
                "from": c.genesis_block,
                "to": c.next_block.saturating_sub(1),
                "bridge_blocks": c.blocks.len(),
            }),
            None => Value::Null,
        };
        let note_val = if notes.is_empty() {
            Value::Null
        } else {
            json!(notes.join(" "))
        };

        Ok(json!({
            "account": acct,
            "account_kind": kind,
            "eth_dests": dest_strings,
            "gap_limit": gap,
            "scheme": "names-app:lez_bridge",
            "reading": Value::Null,
            "found": found_out,
            "added": added,
            "repaired": repaired_out,
            "paid_dropped": paid_dropped,
            "note": note_val,
            "notes": notes,
            "scanned": {
                "eth_exit_leaves": eth_leaves_count,
                "lez_blocks": lez_blocks_json,
                "combinations": scanned_combos,
            },
            "wallet_calls": calls,
            "limits": exit_recovery_limits(),
        }))
    }

    // ── Status ──────────────────────────────────────────────────────────

    pub(crate) fn names_status(&self) -> Result<Value, String> {
        let (connected, accounts) = self.granted()?;
        let mut v = json!({ "mode": "names", "connected": connected, "accounts": accounts, "token_source": { "accepted": false, "request": null } });
        if connected {
            match self.token_source(true) {
                Ok((accepted, req)) => v["token_source"] = json!({ "accepted": accepted, "request": req }),
                Err(e) => v["token_source"]["problem"] = Value::from(e),
            }
        }
        v["needs"] = if !connected {
            Value::from("connect")
        } else if !accounts.iter().any(|a| a["kind"] == "private") {
            Value::from("private_account")
        } else if v["token_source"]["accepted"] != true {
            Value::from("token_source")
        } else {
            Value::Null
        };
        Ok(v)
    }
}

/// Maximum number of Ethereum withdrawal addresses accepted by one `recover_exits` scan.
pub(crate) const MAX_RECOVER_ETH_DESTS: usize = 8;

/// Parses `eth_dests` for `recover_exits`: a JSON array of 1–8 valid non-zero, non-vault
/// Ethereum `0x` addresses (EIP-55 checksum checked when mixed-case), deduplicated in order.
pub(crate) fn parse_recover_eth_dests(eth_dests: &str, vault: &[u8; 20]) -> Result<Vec<[u8; 20]>, String> {
    let parsed: Value = serde_json::from_str(eth_dests.trim()).map_err(|_| {
        "eth_dests must be a JSON array of 1 to 8 Ethereum 0x addresses (for example [\"0x…\"])".to_owned()
    })?;
    let list = parsed.as_array().ok_or_else(|| {
        "eth_dests must be a JSON array of 1 to 8 Ethereum 0x addresses (for example [\"0x…\"])".to_owned()
    })?;
    if list.is_empty() {
        return Err(
            "give 1 to 8 Ethereum withdrawal addresses: nothing on chain names the Ethereum recipient, so recovering unredeemed burns needs the address(es) you sent back to".to_owned(),
        );
    }
    if list.len() > MAX_RECOVER_ETH_DESTS {
        return Err(format!("give at most {MAX_RECOVER_ETH_DESTS} Ethereum withdrawal addresses per scan"));
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let s = item.as_str().ok_or_else(|| "each entry in eth_dests must be an Ethereum 0x address string".to_owned())?;
        let addr = util::eth_address(s)?;
        if util::bad_checksum(s) {
            return Err(format!(
                "address {s} has capital letters that don't match its EIP-55 checksum: it probably has a typo; copy it again"
            ));
        }
        if addr == [0; 20] || addr == *vault {
            return Err("the zero address and the vault itself can't receive a release".to_owned());
        }
        if !out.contains(&addr) {
            out.push(addr);
        }
    }
    Ok(out)
}

pub(crate) fn exit_recovery_limits() -> Value {
    json!([
        "Recovery needs your Names Wallet credentials plus the Ethereum withdrawal address(es) you sent back to (1 to 8 addresses): nothing on chain names the Ethereum recipient.",
        "Fee choices from every relay-fee menu the vault's history shows (up to 16 newest earlier values per token and denomination, plus the current menu and 0 for self-relay) are tried, at the cost of one Ethereum log read per deployment and extra wallet calls for any earlier menu values. If the menu history cannot be read or is malformed, recovery falls back to the current menu plus 0 and says so. If a token has events whose latest event differs from its read current menus (including when the current menu is now empty), or has no events while a read current menu is non-empty, recovery notes that the RPC's log history looks incomplete (an RPC that kept the latest event but pruned older ones is not detected). Compare words for menu fees are withheld when the history or the vault's current menu could not be read, the history looks incomplete, or a fee moved position (fee 0 stays choice 0); a later run fills in missing words once confirmed, and filled-in words are final (a later run with fuller history does not take them back).",
        "A burn's result is decided from its Logos transaction receipt where the transaction hash is known and the network gives receipts, otherwise from the Ethereum vault/gate check (never from the account balance). A burn that was included in a Logos block but reverted is found too: for a public send-back it starts in the checking stage without a transaction hash and settles by the Ethereum vault/gate check (on a bridge without a committee gate, such a burn that didn't apply stays in checking, even where the network serves receipts); for a private account it is listed as burned on Logos (found by recovery) until Ethereum records it."
    ])
}

/// Maximum number of distinct earlier-menu fee values tried per `(token, denomination)` in one
/// `recover_exits` scan (the newest ones are kept; fee `0` and the current menu are always tried).
pub(crate) const MAX_EARLIER_MENU_FEES: usize = 16;

/// Checks whether a token's latest `RelayFeeMenuSet` event matches its read current menus,
/// skipping denominations whose menu was not read (`None`, e.g. a vault denomination that LEZ
/// does not list yet) and allowing read denominations appended after the last event (empty).
fn menus_match_current(latest_event: &[Vec<u128>], current: &[Option<Vec<u128>>]) -> bool {
    if latest_event.len() > current.len() {
        return false;
    }
    for (i, cur_opt) in current.iter().enumerate() {
        let Some(cur_menu) = cur_opt.as_deref() else {
            continue;
        };
        let ev_menu = latest_event.get(i).map(Vec::as_slice).unwrap_or(&[]);
        if ev_menu != cur_menu {
            return false;
        }
    }
    true
}

/// Reads per-denomination current relay-fee menus from `reg` denomination rows, returning `None`
/// for rows marked `"relay_fee_menu_read": false` (not read from the vault).
fn read_current_menus(denoms: &[Value]) -> Vec<Option<Vec<u128>>> {
    denoms
        .iter()
        .map(|drow| {
            if drow["relay_fee_menu_read"].as_bool() == Some(false) {
                return None;
            }
            Some(
                drow["relay_fee_menu"]
                    .as_array()
                    .map(|m| m.iter().filter_map(|item| item["value"].as_str().and_then(|s| units(s).ok())).collect())
                    .unwrap_or_default(),
            )
        })
        .collect()
}

/// Decides completeness once per token over every denomination row whose menu was read.
///
/// - In partial mode (`partial_no_vault == true`), the vault's current menus weren't read directly,
///   so completeness cannot be confirmed and this returns `false`.
/// - When the token has no `RelayFeeMenuSet` events at all (`token_hist.is_none()`), the all-empty
///   shortcut applies: returns `true` iff every read current menu is empty.
/// - When the token has events (`Some(th)`), requires `menus_match_current` over every read row
///   (even when every read current menu is empty, e.g. after a clearing event `[[]]`).
fn token_menu_history_complete(
    denoms: &[Value],
    token_hist: Option<&crate::vault::TokenMenuHistory>,
    partial_no_vault: bool,
) -> bool {
    if partial_no_vault {
        return false;
    }
    let current_menus = read_current_menus(denoms);
    match token_hist {
        None => !current_menus.iter().any(|m| m.as_ref().is_some_and(|v| !v.is_empty())),
        Some(th) => menus_match_current(&th.latest_menus, &current_menus),
    }
}

/// Returns the symbols of tokens whose `RelayFeeMenuSet` log history fails the per-token
/// completeness check against the read current menus (skipping denomination rows marked
/// `"relay_fee_menu_read": false`, and allowing all-empty current menus only when the token has
/// no events at all).
fn incomplete_menu_history_tokens(
    d: &config::Deployment,
    reg: &Value,
    menu_history: &std::collections::HashMap<[u8; 20], crate::vault::TokenMenuHistory>,
) -> Vec<String> {
    let mut incomplete = Vec::new();
    let Some(reg_tokens) = reg["tokens"].as_array() else {
        return incomplete;
    };
    for t in &d.tokens {
        let Some(row) = reg_tokens.iter().find(|r| r["symbol"] == t.symbol.as_str()) else {
            continue;
        };
        let Some(denoms) = row["denoms"].as_array() else {
            continue;
        };
        if !token_menu_history_complete(denoms, menu_history.get(&t.eth_token), false) {
            incomplete.push(t.symbol.clone());
        }
    }
    incomplete
}

pub(crate) const WORDS_NOTE_HISTORY_UNREAD: &str =
    "Compare words can't be rebuilt because the relay-fee menu history could not be read in full.";
pub(crate) const WORDS_NOTE_CURRENT_MENU_UNREAD: &str =
    "Compare words can't be rebuilt because the vault's current relay-fee menu could not be read.";
pub(crate) const WORDS_NOTE_MOVED_POSITION: &str =
    "Compare words can't be rebuilt because this fee sat at more than one menu position.";
pub(crate) const WORDS_NOTE_HISTORY_DISAGREES: &str =
    "Compare words can't be rebuilt because the history and the vault's current menu disagree.";

#[derive(Clone)]
pub(crate) struct ExitCandidateSpec {
    pub(crate) token: config::Token,
    pub(crate) denom_index: usize,
    pub(crate) denom: u128,
    pub(crate) withdraw_fee: u128,
    pub(crate) recipient: [u8; 20],
    pub(crate) fee_choice: Option<u8>,
    pub(crate) fee_from: Option<&'static str>,
    pub(crate) words_fee_choice: Option<u8>,
    pub(crate) words_note: Option<&'static str>,
    pub(crate) menu_read: bool,
    pub(crate) history_complete: bool,
    pub(crate) fee: u128,
    pub(crate) ctx: Vec<u8>,
}

/// Hands over the prefetched `first = 0` `app_secret` batch only when `next_first == 0` and
/// the spec's derivation context matches `first_ctx` (never assuming `spec_idx == 0`).
pub(crate) fn take_prefetched_first_batch(
    prefetched: &mut Option<Vec<[u8; 32]>>,
    first_ctx: Option<&[u8]>,
    spec_ctx: &[u8],
    next_first: u64,
) -> Option<Vec<[u8; 32]>> {
    if next_first == 0 && first_ctx == Some(spec_ctx) {
        prefetched.take()
    } else {
        None
    }
}

/// Returns the `exit_context` of the first scannable candidate (always fee `0`) so the caller
/// can check `RFP022/exit` approval before issuing any Ethereum log read.
fn first_exit_candidate_ctx(
    d: &config::Deployment,
    cfg: &[u8; 32],
    reg: &Value,
    eth_dests: &[[u8; 20]],
) -> Option<Vec<u8>> {
    let recipient = eth_dests.first()?;
    let reg_tokens = reg["tokens"].as_array()?;
    for t in &d.tokens {
        let Some(row) = reg_tokens.iter().find(|r| r["symbol"] == t.symbol.as_str()) else {
            continue;
        };
        let Some(denoms) = row["denoms"].as_array() else {
            continue;
        };
        for drow in denoms {
            if let Some(denom) = drow["value"].as_str().and_then(|s| units(s).ok()) {
                return Some(wallet::exit_context(cfg, &t.eth_token, denom, recipient, 0));
            }
        }
    }
    None
}

/// Partitions scanned tokens (those with at least one scannable denomination in `reg`) into
/// `(with_logs, without_logs)` depending on whether `menu_history` holds any non-zero fee for at
/// least one of that token's scannable denominations (ignoring unrelated tokens in vault logs).
fn partition_scanned_tokens_by_history_fees(
    d: &config::Deployment,
    reg: &Value,
    menu_history: Option<&std::collections::HashMap<[u8; 20], crate::vault::TokenMenuHistory>>,
) -> (Vec<String>, Vec<String>) {
    let mut with_logs = Vec::new();
    let mut without_logs = Vec::new();
    let Some(reg_tokens) = reg["tokens"].as_array() else {
        return (with_logs, without_logs);
    };
    for t in &d.tokens {
        let Some(row) = reg_tokens.iter().find(|r| r["symbol"] == t.symbol.as_str()) else {
            continue;
        };
        let Some(denoms) = row["denoms"].as_array() else {
            continue;
        };
        let scannable_indices: Vec<usize> = denoms
            .iter()
            .enumerate()
            .filter_map(|(i, drow)| drow["value"].as_str().and_then(|s| units(s).ok()).map(|_| i))
            .collect();
        if scannable_indices.is_empty() {
            continue;
        }
        let has_logs = menu_history
            .and_then(|h| h.get(&t.eth_token))
            .is_some_and(|th| scannable_indices.iter().any(|&i| th.has_any_fee(i)));
        if has_logs {
            with_logs.push(t.symbol.clone());
        } else {
            without_logs.push(t.symbol.clone());
        }
    }
    (with_logs, without_logs)
}

pub(crate) fn build_exit_candidate_specs(
    d: &config::Deployment,
    cfg: &[u8; 32],
    reg: &Value,
    menu_history: Option<&std::collections::HashMap<[u8; 20], crate::vault::TokenMenuHistory>>,
    eth_dests: &[[u8; 20]],
    use_latest_history_as_current: bool,
) -> (Vec<ExitCandidateSpec>, usize) {
    let mut out = Vec::new();
    let mut earlier_skipped = 0usize;
    let Some(reg_tokens) = reg["tokens"].as_array() else {
        return (out, earlier_skipped);
    };
    for t in &d.tokens {
        let Some(row) = reg_tokens.iter().find(|r| r["symbol"] == t.symbol.as_str()) else {
            continue;
        };
        let Some(denoms) = row["denoms"].as_array() else {
            continue;
        };
        let token_hist = menu_history.and_then(|h| h.get(&t.eth_token));
        let token_complete = menu_history.is_some()
            && token_menu_history_complete(denoms, token_hist, use_latest_history_as_current);
        for (denom_index, drow) in denoms.iter().enumerate() {
            let Some(denom) = drow["value"].as_str().and_then(|s| units(s).ok()) else {
                continue;
            };
            let withdraw_fee = drow["withdraw_fee"].as_str().and_then(|s| units(s).ok()).unwrap_or(0);
            let mut fees: Vec<(Option<u8>, Option<&'static str>, Option<u8>, Option<&'static str>, u128)> =
                vec![(Some(0), None, Some(0), None, 0)];
            let menu_was_read = drow["relay_fee_menu_read"].as_bool() != Some(false);
            let row_menu_read = !use_latest_history_as_current && menu_was_read;
            let reg_menu: Vec<u128> = drow["relay_fee_menu"]
                .as_array()
                .map(|m| m.iter().filter_map(|item| item["value"].as_str().and_then(|s| units(s).ok())).collect())
                .unwrap_or_default();
            let current_menu: &[u128] = if !reg_menu.is_empty() {
                &reg_menu
            } else if use_latest_history_as_current {
                token_hist
                    .and_then(|th| th.latest_menus.get(denom_index))
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            } else {
                &[]
            };
            for (mi, &f) in current_menu.iter().enumerate() {
                if !fees.iter().any(|(_, _, _, _, existing)| *existing == f) {
                    let choice = u8::try_from(mi + 1).unwrap_or(u8::MAX);
                    let (words_choice, words_note) = if use_latest_history_as_current || !menu_was_read {
                        (None, Some(WORDS_NOTE_CURRENT_MENU_UNREAD))
                    } else {
                        match menu_history {
                            None => (None, Some(WORDS_NOTE_HISTORY_UNREAD)),
                            Some(_) => match token_hist {
                                None => (None, Some(WORDS_NOTE_HISTORY_UNREAD)),
                                Some(th) => match th.unique_position_for(denom_index, f) {
                                    Some(None) => (None, Some(WORDS_NOTE_MOVED_POSITION)),
                                    Some(Some(pos)) if pos == mi && token_complete => (Some(choice), None),
                                    Some(Some(_)) | None => (None, Some(WORDS_NOTE_HISTORY_DISAGREES)),
                                },
                            },
                        }
                    };
                    let fee_choice = if use_latest_history_as_current || !menu_was_read {
                        words_choice
                    } else {
                        Some(choice)
                    };
                    fees.push((fee_choice, None, words_choice, words_note, f));
                }
            }
            if let Some(hist_fees) = token_hist.and_then(|th| th.by_denom_newest.get(denom_index)) {
                let mut earlier_added = 0usize;
                for entry in hist_fees {
                    if !fees.iter().any(|(_, _, _, _, existing)| *existing == entry.fee) {
                        if earlier_added < MAX_EARLIER_MENU_FEES {
                            let (words_choice, words_note) = if use_latest_history_as_current || !menu_was_read {
                                (None, Some(WORDS_NOTE_CURRENT_MENU_UNREAD))
                            } else {
                                match entry.unique_position {
                                    None => (None, Some(WORDS_NOTE_MOVED_POSITION)),
                                    Some(_) if !token_complete => (None, Some(WORDS_NOTE_HISTORY_DISAGREES)),
                                    Some(pos) => match u8::try_from(pos + 1).ok() {
                                        Some(c) => (Some(c), None),
                                        None => (None, Some(WORDS_NOTE_MOVED_POSITION)),
                                    },
                                }
                            };
                            fees.push((None, Some("earlier menu"), words_choice, words_note, entry.fee));
                            earlier_added += 1;
                        } else {
                            earlier_skipped += 1;
                        }
                    }
                }
            }
            for recipient in eth_dests {
                for &(fee_choice, fee_from, words_fee_choice, words_note, fee) in &fees {
                    let ctx = wallet::exit_context(cfg, &t.eth_token, denom, recipient, fee);
                    out.push(ExitCandidateSpec {
                        token: t.clone(),
                        denom_index,
                        denom,
                        withdraw_fee,
                        recipient: *recipient,
                        fee_choice,
                        fee_from,
                        words_fee_choice,
                        words_note,
                        menu_read: row_menu_read,
                        history_complete: token_complete,
                        fee,
                        ctx,
                    });
                }
            }
        }
    }
    (out, earlier_skipped)
}
