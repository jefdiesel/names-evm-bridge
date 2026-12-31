// SPDX-License-Identifier: MIT OR Apache-2.0
//! Taking a deposit back on Ethereum (the vault's `reclaim`): for a deposit that was never claimed on LEZ, once the
//! bridge was shut down for good (`windDown`) and its last update fixed the list of claimed deposits (`finalState`).
//!
//! The proof needs the deposit's MASTER secret `s`, which this app never has: the Names Wallet gives only
//! `k = SHA256("RFP022/ck" | s)` (`wallet.rs`). So the person gives a file each time: the deposit page's claim file
//! (`masterSecret`), or what `lez-bridge deposit-secret` wrote from the wallet's recovery phrase (one line of hex) for a
//! deposit this computer lists. The secret is read for one call, goes to the helper's stdin and nowhere else.
//!
//! The helper (`release-prover.sh reclaim`) also needs the bridge's final state with its list of claims, a public file
//! that the operator publishes; it refuses any file that doesn't hash to the vault's `finalState()`. The finished proof
//! still has to be turned into the short form Ethereum takes; no payout service does that for a take-back today.

use crate::config::Deployment;
use crate::eth::{self, Words};
use crate::jobs::Spec;
use crate::util::{self, hex0x, hex32, sha256, units};
use crate::{bridge_code, relayed, sendback, store, wallet, withdraw, Bridge, VaultEvents};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// One reclaim on an M4 (45 s, 2.3 GB: docs/PLAN-PAYOUT-SERVICE.md).
pub const PROOF_S: u64 = 45;
pub const PROOF_PEAK_MB: u64 = 2700;
/// No state file comes near this: 32 bytes for each claim ever made.
const MAX_STATE: u64 = 256 << 20;

pub const NO_MASTER: &str = "This claim file has no master secret, so it can claim the deposit on Logos but not take it back on Ethereum. Use the file the deposit page saved when you deposited.";
pub const NOT_SHUT_DOWN: &str = "This bridge is still running, so the deposit can't be taken back. That opens only if the bridge is shut down for good.";
pub const NOT_FINAL: &str = "The bridge is shut down, but Ethereum still waits for its last update, which fixes the list of deposits that arrived. Your deposit stays in the vault. Check again later.";
pub const NOT_FINAL_DEPOSIT: &str = "This deposit isn't final on Ethereum yet. Check again in 15 minutes.";
pub const PAUSED: &str = "Taking deposits back is paused by the bridge's operator. Your deposit stays in the vault. Check again later.";
pub const NO_WAY_BACK: &str = "This bridge's vault has no way to take a deposit back.";
pub const LAST_STEP: &str = "Your proof is done and can only pay the address you gave. The last step needs an x86 Linux computer with Docker: it turns the proof into the short form Ethereum accepts (the steps are in the bridge's code, public-demo/RUNBOOK.md, section 25). You can hand the proof to anyone. No service does this for you yet.";

/// The master secret, wiped when it goes out of scope.
struct Master([u8; 32]);

impl Drop for Master {
    fn drop(&mut self) {
        for b in self.0.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

/// The deposit a person's file names. Everything but the secret is public.
struct Deposit {
    master: Master,
    token: [u8; 20],
    denom_index: u32,
    amount: u128,
    account: [u8; 32],
    commitment: [u8; 32],
}

pub fn reclaimed_topic() -> [u8; 32] {
    util::keccak(b"Reclaimed(bytes32,address,uint32,address,address,uint256)")
}

/// `nf_rc = SHA256("RFP022/nfrc" | s)`: what the vault marks as paid back.
pub fn reclaim_nullifier(master: &[u8; 32]) -> [u8; 32] {
    sha256(&[b"RFP022/nfrc", master])
}

/// `abi.encode(cfgId, depositRoot, finalState, nullifier, token, denom, recipient, relayer, relayFee)`, without a relayer.
pub fn reclaim_journal(cfg: &[u8; 32], root: &[u8; 32], fin: &[u8; 32], nf: &[u8; 32], token: &[u8; 20], denom: u128, recipient: &[u8; 20]) -> Vec<u8> {
    [*cfg, *root, *fin, *nf, eth::word_address(token), wallet::u256(denom), eth::word_address(recipient), [0; 32], [0; 32]].concat()
}

/// `reclaim(seal, depositRoot, nullifier, token, denomIndex, recipient, relayer = 0, relayFee = 0)`.
pub fn reclaim_calldata(seal: &[u8], root: &[u8; 32], nf: &[u8; 32], token: &[u8; 20], denom_index: u32, recipient: &[u8; 20]) -> Vec<u8> {
    let words = [eth::word_u64(8 * 32), *root, *nf, eth::word_address(token), eth::word_u64(u64::from(denom_index)), eth::word_address(recipient), [0; 32], [0; 32], eth::word_u64(seal.len() as u64)];
    let mut d = eth::calldata("reclaim(bytes,bytes32,bytes32,address,uint32,address,address,uint256)", &words);
    d.extend(seal);
    d.resize(d.len() + (32 - seal.len() % 32) % 32, 0);
    d
}

fn is_bare_secret(text: &str) -> bool {
    hex32(text.trim()).is_ok()
}

impl Bridge {
    fn tb_all(&self) -> Result<Vec<Value>, String> {
        match self.store().load()?.get("take_backs") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(l)) => Ok(l.clone()),
            Some(_) => Err("positions.json: \"take_backs\" is not a list".to_owned()),
        }
    }

    fn tb_get(&self, id: &str) -> Result<Value, String> {
        self.tb_all()?.into_iter().find(|t| t["id"] == id).ok_or_else(|| format!("there is no take-back {id} on this computer"))
    }

    fn tb_put(&self, rec: &Value) -> Result<(), String> {
        let mut list = self.tb_all()?;
        match list.iter_mut().find(|x| x["id"] == rec["id"]) {
            Some(x) => *x = rec.clone(),
            None => list.push(rec.clone()),
        }
        let s = self.store();
        let mut all = s.load()?;
        all["take_backs"] = Value::from(list);
        s.save(&all)
    }

    fn tb_dir(&self, id: &str) -> PathBuf {
        self.data.join("take-back").join(id)
    }

    /// The deposit in the person's file: a claim file, or a bare master secret of a deposit this computer lists.
    fn tb_deposit(&self, source: &str, d: &Deployment) -> Result<Deposit, String> {
        let text = if is_bare_secret(source) { source.trim().to_owned() } else { relayed::read_source(source).map_err(|r| r.message)? };
        if !is_bare_secret(&text) {
            let (f, master) = relayed::parse_take_back_file(&text, d).map_err(|r| r.message)?;
            let master = Master(master.ok_or(NO_MASTER)?);
            return Ok(Deposit { master, token: f.token, denom_index: f.denom_index, amount: f.amount, account: f.account, commitment: f.commitment });
        }
        let master = Master(hex32(text.trim())?);
        let k = Master(sha256(&[b"RFP022/ck", &master.0]));
        let cfg = hex32(&d.cfg_id)?;
        for row in self.store().load()?["deposits"].as_array().into_iter().flatten() {
            let (Ok(token), Ok(amount), Ok(account), Ok(commitment)) = (
                util::eth_address(row["eth_token"].as_str().unwrap_or_default()),
                units(row["denom"].as_str().unwrap_or_default()),
                util::lez_account(row["account"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default()),
                hex32(row["commitment"].as_str().unwrap_or_default()),
            ) else { continue };
            if wallet::deposit_commitment(&k.0, &account, &token, amount, &cfg) == commitment {
                return Ok(Deposit { master, token, denom_index: row["denom_index"].as_u64().unwrap_or(0) as u32, amount, account, commitment });
            }
        }
        Err("This secret belongs to no deposit this computer lists for this bridge. Find your deposits first (Find my money), then try again.".to_owned())
    }

    fn tb_word(&self, d: &Deployment, signature: &str, words: &[[u8; 32]]) -> Result<[u8; 32], String> {
        Words(&self.eth_for(d.chain_id)?.call(&d.vault, &eth::calldata(signature, words))?).word(0)
    }

    /// Where the bridge stands: `(stage, reason, finalState)`; `ready` when a deposit can be taken back.
    fn tb_open(&self, d: &Deployment) -> Result<(&'static str, &'static str, [u8; 32]), String> {
        let down = match self.tb_word(d, "windDownAt()", &[]) {
            Ok(w) => w,
            // A vault from before the shutdown existed reverts; anything else is an outage and says so itself.
            Err(e) if e.to_lowercase().contains("revert") || e == "short ABI answer" => return Ok(("never", NO_WAY_BACK, [0; 32])),
            Err(e) => return Err(e),
        };
        if down == [0; 32] {
            return Ok(("running", NOT_SHUT_DOWN, [0; 32]));
        }
        let fin = self.tb_word(d, "finalState()", &[])?;
        if fin == [0; 32] {
            return Ok(("closing", NOT_FINAL, fin));
        }
        if self.tb_word(d, "reclaimsFrozen()", &[])? != [0; 32] {
            return Ok(("paused", PAUSED, fin));
        }
        Ok(("ready", "", fin))
    }

    fn tb_spent(&self, d: &Deployment, nf: &[u8; 32]) -> Result<bool, String> {
        Ok(self.tb_word(d, "reclaimNullifierSpent(bytes32)", &[*nf])? != [0; 32])
    }

    /// `take_back_check(file)`: whose deposit this is, and whether it can be taken back now. Starts and keeps nothing.
    pub(crate) fn take_back_check_now(&mut self, source: &str) -> Result<Value, String> {
        let d = self.deployment().clone();
        let dep = self.tb_deposit(source, &d)?;
        let (events, finalized) = match self.read_events_for(&d, self.log_budget())? {
            VaultEvents::Done { events, finalized, .. } => (events, finalized),
            VaultEvents::Reading { progress, .. } => return Ok(json!({ "stage": "reading", "reading": progress.to_json() })),
        };
        let Some(event) = events.iter().find(|e| e.commitment == dep.commitment && e.token == dep.token && e.denom_index == dep.denom_index) else {
            return Err("This deposit isn't in this bridge's vault on Ethereum.".to_owned());
        };
        let nf = reclaim_nullifier(&dep.master.0);
        let (mut stage, mut reason, _) = self.tb_open(&d)?;
        if !matches!(stage, "never" | "running") && self.tb_spent(&d, &nf)? {
            (stage, reason) = ("paid", "This deposit was already taken back on Ethereum.");
        }
        if stage == "ready" && event.block > finalized.number {
            (stage, reason) = ("closing", NOT_FINAL_DEPOSIT);
        }
        let missing = if stage == "ready" { self.helper_that_makes(&d, true).err() } else { None };
        let t = d.tokens.iter().find(|t| t.eth_token == dep.token).ok_or("this bridge doesn't list the deposit's token")?;
        Ok(json!({
            "id": tb_id(&dep.commitment), "stage": stage, "reason": reason, "bridge": d.label,
            "amount_text": format!("{} {}", util::format_amount(dep.amount, t.decimals), t.symbol),
            "account": crate::lez::b58(&dep.account), "nullifier": hex0x(&nf),
            "helper": missing.is_none(), "helper_reason": missing,
        }))
    }

    /// `take_back_prove(file, {recipient, state_file})`: starts the helper's proof. The secret goes to its stdin only.
    pub(crate) fn take_back_prove_now(&mut self, source: &str, options: &Value) -> Result<Value, String> {
        let d = self.deployment().clone();
        let to = options["recipient"].as_str().unwrap_or_default().trim();
        let recipient = util::eth_address(to).map_err(|_| "Type the Ethereum address that gets the money back (0x and 40 characters).")?;
        if util::bad_checksum(to) {
            return Err("This Ethereum address has a typing mistake: its capital letters don't fit. Copy it again.".to_owned());
        }
        if recipient == [0; 20] || recipient == d.vault {
            return Err("The bridge can't pay this address. Use your own Ethereum address.".to_owned());
        }
        let state = options["state_file"].as_str().unwrap_or_default().trim();
        let state = PathBuf::from(state.strip_prefix("file://").unwrap_or(state));
        if !state.is_absolute() || !std::fs::metadata(&state).is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= MAX_STATE) {
            return Err("Choose the bridge's final list of claims: the file its operator published when the bridge was shut down.".to_owned());
        }
        let dep = self.tb_deposit(source, &d)?;
        let nf = reclaim_nullifier(&dep.master.0);
        let (stage, reason, fin) = self.tb_open(&d)?;
        if stage != "ready" {
            return Err(reason.to_owned());
        }
        if self.tb_spent(&d, &nf)? {
            return Err("This deposit was already taken back on Ethereum. Nothing was started.".to_owned());
        }
        let id = tb_id(&dep.commitment);
        let old = self.tb_get(&id).ok();
        if let Some(o) = &old {
            if self.tb_job_state(o) == "running" {
                return Err("The proof for this deposit is already being made.".to_owned());
            }
        }
        let mut argv = match self.helper_that_makes(&d, true) {
            Ok(a) => a,
            Err(why) => return Ok(json!({ "needs": "prover", "request": null, "message": why })),
        };
        let (events, finalized) = match self.read_events_for(&d, self.log_budget())? {
            VaultEvents::Done { events, finalized, .. } => (events, finalized),
            VaultEvents::Reading { progress, .. } => return Ok(json!({ "stage": "reading", "reading": progress.to_json() })),
        };
        let events: Vec<_> = events.into_iter().filter(|e| e.block <= finalized.number).collect();
        if !events.iter().any(|e| e.commitment == dep.commitment) {
            return Err(NOT_FINAL_DEPOSIT.to_owned());
        }
        let denoms = |t: &[u8; 20], i: u32| d.tokens.iter().find(|x| &x.eth_token == t)?.denoms.get(i as usize).copied();
        if denoms(&dep.token, dep.denom_index) != Some(dep.amount) {
            return Err("The file's amount is not the one this bridge has for this deposit.".to_owned());
        }
        let text = store::leaves_text(&d.cfg_id, &events, &denoms)?;
        let leaves: Vec<[u8; 32]> = text.lines().map(hex32).collect::<Result<_, _>>()?;
        let root = sendback::root_of(&leaves);
        if events.last().map(|e| e.root) != Some(root) {
            return Err("The deposits read now don't give the vault's own root. Nothing was started; try again.".to_owned());
        }
        let (lez_chain, zone, program) = (hex32(d.bridge["lez_chain_id"].as_str().unwrap_or_default())?, hex32(d.bridge["zone_id"].as_str().unwrap_or_default())?, util::lez_account(&d.bridge_program)?);
        let cfg = hex32(&d.cfg_id)?;
        if bridge_code::cfg_id_of(d.chain_id, &d.vault, &lez_chain, &zone, &program) != cfg {
            return Err("This app's record of the bridge doesn't give the bridge's own id. Nothing was started.".to_owned());
        }
        let dir = self.tb_dir(&id);
        // A new try starts clean: an old proof may pay another address.
        let _ = std::fs::remove_dir_all(&dir);
        util::private_dir(&dir).map_err(|e| e.to_string())?;
        let leaves_path = dir.join("leaves.txt");
        util::write_private(&leaves_path, text.as_bytes()).map_err(|e| e.to_string())?;
        let image = self.reclaim_image(&d)?;
        let zero = eth::addr_hex(&[0; 20]);
        for (k, v) in [
            ("reclaim", ""), ("--secret-file", "/dev/stdin"), ("--dest", &hex0x(&dep.account)), ("--token", &eth::addr_hex(&dep.token)),
            ("--denom", &dep.amount.to_string()), ("--chain-id", &d.chain_id.to_string()), ("--vault", &eth::addr_hex(&d.vault)),
            ("--lez-chain-id", &hex0x(&lez_chain)), ("--zone-id", &hex0x(&zone)), ("--program-id", &hex0x(&program)),
            ("--leaves", &leaves_path.display().to_string()), ("--state", &state.display().to_string()), ("--final-state", &hex0x(&fin)),
            ("--recipient", &eth::addr_hex(&recipient)), ("--relayer", &zero), ("--relay-fee", "0"), ("--out", &dir.display().to_string()),
            ("--image-id", &hex0x(&image)), ("--verifier", &self.verifier_version_read(&d)?), ("--prove", ""),
        ] {
            argv.push(k.to_owned());
            if !v.is_empty() {
                argv.push(v.to_owned());
            }
        }
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]).env("RISC0_PROVER", "local").env("RAYON_NUM_THREADS", "4");
        let job = self.start_job(Spec {
            kind: "reclaim_proof".into(), subject: id.clone(), steps: vec![cmd], dry_run: false, guarded: false,
            prove_estimate_s: PROOF_S, peak_estimate_mb: PROOF_PEAK_MB, meta: json!({ "take_back": id }), inputs: vec![Some(hex0x(&dep.master.0).into_bytes())],
        })?;
        let t = d.tokens.iter().find(|t| t.eth_token == dep.token).ok_or("this bridge doesn't list the deposit's token")?;
        let rec = json!({
            "id": id, "deployment": d.name, "eth_token": eth::addr_hex(&dep.token), "denom": dep.amount.to_string(), "denom_index": dep.denom_index,
            "amount_text": format!("{} {}", util::format_amount(dep.amount, t.decimals), t.symbol), "recipient": util::checksum_address(&recipient),
            "nullifier": hex0x(&nf), "root": hex0x(&root), "final_state": hex0x(&fin), "job": job["id"], "started": util::now_ms(),
        });
        self.tb_put(&rec)?;
        self.tb_view(rec)
    }

    fn tb_job_state(&self, r: &Value) -> String {
        r["job"].as_str().and_then(|j| self.cli_job_state(j).ok()).and_then(|j| j["state"].as_str().map(str::to_owned)).unwrap_or_default()
    }

    fn tb_dep(&self, r: &Value) -> Result<Deployment, String> {
        let name = r["deployment"].as_str().unwrap_or_default();
        self.deployment_named(name).ok_or_else(|| format!("This was started on \"{name}\", a bridge this app doesn't list any more. Add it again under Settings."))
    }

    fn tb_journal(&self, r: &Value, d: &Deployment) -> Result<Vec<u8>, String> {
        let h = |k: &str| hex32(r[k].as_str().unwrap_or_default());
        let a = |k: &str| util::eth_address(r[k].as_str().unwrap_or_default());
        Ok(reclaim_journal(&hex32(&d.cfg_id)?, &h("root")?, &h("final_state")?, &h("nullifier")?, &a("eth_token")?, units(r["denom"].as_str().unwrap_or("0"))?, &a("recipient")?))
    }

    /// One take-back as it stands: `proving`, `stopped`, `proved`, `sealed` or `paid`.
    fn tb_view(&self, mut r: Value) -> Result<Value, String> {
        let d = self.tb_dep(&r)?;
        let job = self.tb_job_state(&r);
        if r["paid_tx"].is_null() && !matches!(job.as_str(), "running" | "paused") && self.tb_spent(&d, &hex32(r["nullifier"].as_str().unwrap_or_default())?)? {
            let eth = self.eth_for(d.chain_id)?;
            let latest = eth.block("latest")?.number;
            let (logs, _) = eth::read_logs_range(eth.as_ref(), &d.vault, &reclaimed_topic(), d.vault_create_block, latest, None)?;
            // Paid only once Ethereum's own event is found, as for a payout.
            if let Some(l) = logs.iter().find(|l| l["topics"][1].as_str().is_some_and(|t| t.eq_ignore_ascii_case(r["nullifier"].as_str().unwrap_or_default()))) {
                r["paid_tx"] = l["transactionHash"].clone();
                // Someone else holding the same secret can pay another address: the event says whom.
                r["paid_to"] = json!(Words(&util::hex_bytes(l["data"].as_str().unwrap_or_default())?).address(1).map(|a| util::checksum_address(&a)).ok());
                self.tb_put(&r)?;
            }
        }
        let dir = self.tb_dir(r["id"].as_str().unwrap_or_default());
        let mut error = Value::Null;
        let (stage, text) = if r["paid_tx"].is_string() {
            ("paid", "")
        } else if r["seal"].is_string() {
            ("sealed", "Send this transaction from any Ethereum wallet. It can only pay the address above.")
        } else {
            match job.as_str() {
                "running" | "paused" => ("proving", "This computer is making the proof (about a minute). Keep the app open. Nothing is sent."),
                "done" if tb_proof_is(&dir, &self.tb_journal(&r, &d)?) => ("proved", LAST_STEP),
                state => {
                    let j = r["job"].as_str().and_then(|j| self.cli_job_state(j).ok()).unwrap_or(Value::Null);
                    error = match (state, j["error"]["message"].as_str()) {
                        ("done", _) => json!("The finished proof is not for this deposit and address, so it was not kept. Try again."),
                        (_, Some(m)) => json!(m),
                        _ => json!("The proof was stopped before it was done. Try again."),
                    };
                    ("stopped", "Your deposit stays in the vault. Nothing was sent.")
                }
            }
        };
        let tx = match r["seal"].as_str() {
            Some(seal) if stage == "sealed" => {
                let h = |k: &str| hex32(r[k].as_str().unwrap_or_default());
                let data = reclaim_calldata(&util::hex_bytes(seal)?, &h("root")?, &h("nullifier")?, &util::eth_address(r["eth_token"].as_str().unwrap_or_default())?, r["denom_index"].as_u64().unwrap_or(0) as u32, &util::eth_address(r["recipient"].as_str().unwrap_or_default())?);
                json!({ "to": util::checksum_address(&d.vault), "value": "0", "data": hex0x(&data) })
            }
            _ => Value::Null,
        };
        Ok(json!({
            "id": r["id"], "stage": stage, "text": text, "error": error, "bridge": d.label, "amount_text": r["amount_text"], "recipient": r["recipient"],
            "job": r["job"], "started": r["started"], "folder": if stage == "proved" { json!(dir.display().to_string()) } else { Value::Null },
            "transaction": tx, "paid_tx": r["paid_tx"], "paid_to": r["paid_to"],
        }))
    }

    /// `take_backs()`: every take-back on this computer, newest first, as Ethereum shows it now.
    pub(crate) fn take_backs_now(&mut self) -> Result<Value, String> {
        // One that can't be read now says so in its own row and doesn't hide the others.
        let list: Vec<Value> = self.tb_all()?.into_iter().rev().map(|r| {
            let known = json!({ "id": r["id"], "stage": "unread", "text": "", "amount_text": r["amount_text"], "recipient": r["recipient"] });
            self.tb_view(r).unwrap_or_else(|e| { let mut v = known; v["error"] = json!(e); v })
        }).collect();
        Ok(json!({ "take_backs": list }))
    }

    /// `take_back_seal(id, seal)`: keeps the proof's short form once the vault's own verifier takes it, and gives the
    /// transaction to send.
    pub(crate) fn take_back_seal_now(&mut self, id: &str, seal: &str) -> Result<Value, String> {
        let mut r = self.tb_get(id)?;
        let seal = util::hex_bytes(seal.trim())?;
        if seal.len() != withdraw::SEAL_LEN || !withdraw::known_selector(&seal) {
            return Err("That is not a finished proof in its short form: it is 0x and 520 characters.".to_owned());
        }
        let d = self.tb_dep(&r)?;
        let digest = sha256(&[&self.tb_journal(&r, &d)?]);
        {
            let eth = self.eth_for(d.chain_id)?;
            let gate = Words(&eth.call(&d.vault, &eth::calldata("verifier()", &[]))?).address(0)?;
            if let Err(e) = eth.call(&gate, &sendback::verify_calldata(&seal, &self.reclaim_image(&d)?, &digest)) {
                return Err(format!("Ethereum's proof checker refused this proof for this deposit ({e}). Nothing was kept."));
            }
        }
        r["seal"] = json!(hex0x(&seal));
        self.tb_put(&r)?;
        self.tb_view(r)
    }
}

fn tb_id(commitment: &[u8; 32]) -> String {
    format!("tb-{}", &util::to_hex(commitment)[..12])
}

/// Whether the helper left a whole proof with exactly these public values.
fn tb_proof_is(dir: &Path, journal: &[u8]) -> bool {
    dir.join("receipt.bin").exists() && std::fs::read_to_string(dir.join("journal.hex")).ok().and_then(|j| util::hex_bytes(j.trim()).ok()).is_some_and(|j| j == journal)
}
