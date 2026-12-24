// SPDX-License-Identifier: MIT OR Apache-2.0
//! The engine's `Submitter` without the CLI: each send is the CLI's `attest update-public` (or
//! `attest close-job`) step for step, through `lez_core` and `beacon_api_module`:
//! 1. read the instance (config PDA, store PDA; the instance id is recomputed from the config);
//! 2. fetch the update (finality: it must finalize a slot after the store's; period: the period
//!    `next_period_to_fetch` gives) as JSON, encoded to SSZ (`ssz.rs`);
//! 3. the committee that signed, as Helios selects it (by the signature slot's period), from the
//!    cache, else the checkpoint's bootstrap, else the period updates around the store's period;
//! 4. **the native check with the program's own code** (`eth_attest::check`): a refusal sends
//!    nothing and carries the program's `RFP021-Enn`;
//! 5. the message and mentions (`wire.rs`), a dry run (`send_generic_public_transaction`,
//!    `dry_run = true`): its `revert_reason` is the program's refusal or LEZ's cycle cap;
//! 6. unless this submitter only simulates, the real send, its inclusion (`poll_transaction_status`)
//!    and a read back: the store must equal the summary verified in step 4.
//!
//! What each outcome becomes keeps the meaning of the CLI submitter's `read_output`: `Applied`
//! (tx, fee; no block: lez_core does not report one), `Refused` with the code (or "not newer",
//! "no job"), `OverCap` with the signer count, `Reverted` (included, the store did not move), and
//! `Fail` for everything else, including every outcome that leaves it unclear whether a
//! transaction went in (never a second send in the same cycle).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use eth_attest::check::{self, Code};
use eth_attest_core::{InstanceConfig, LcSummary, committee_hash, instance_id, job_address};
use helios_consensus_core::consensus_spec::MainnetConsensusSpec as S;
use helios_consensus_core::types::{FinalityUpdate, GenericUpdate, Update};
use lc_follower::codec::{self, SLOTS_PER_PERIOD};
use lc_follower::engine::{Chain, Fail, Sent, Submitter};
use lc_follower::status::Log;
use lee_core::account::AccountId;
use serde_json::{json, Value};
use ssz::Decode;

use crate::beacon::{BeaconCalls, ModuleBeacon};
use crate::lez::{lez_failure, parse_account_list, LezChain, LezCore, PublicTx};

/// What a send must leave on chain to count as applied.
#[derive(Debug, Clone)]
pub enum After {
    /// The store equals the verified summary.
    Store(Box<LcSummary>),
    /// The job PDA holds an open job on this store (a Begin).
    JobOpen([u8; 32]),
    /// The job PDA is empty (a close).
    JobClosed([u8; 32]),
}

/// A transaction verified and built, not yet sent.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub what: &'static str,
    pub tx: PublicTx,
    pub after: After,
    /// The update's signers (the CLI's "N/512 signers"), for `OverCap`.
    pub signers: Option<u16>,
    /// The store the step was prepared on (Reverted is "it did not move").
    pub prev: Option<LcSummary>,
    pub detail: Value,
}

/// The dry run's report when it says the transaction applies.
#[derive(Debug, Clone, PartialEq)]
pub struct DryRun {
    pub cycles: Option<u64>,
    pub fee_at_head: Option<u128>,
    pub report: Value,
}

/// Which send.
#[derive(Debug, Clone, Copy)]
pub enum Step<'a> {
    Finality,
    Begin(&'a Path),
    Finish(&'a Path),
    Close([u8; 32]),
}

pub struct ModuleSubmitter<L: LezCore, B: BeaconCalls> {
    pub chain: LezChain<L>,
    pub beacon: ModuleBeacon<B>,
    pub operator: [u8; 32],
    /// The committee cache (`<persistence>/committees`).
    pub committees: PathBuf,
    /// `send_generic_public_transaction`'s `fee_params_json` (empty: the wallet's defaults).
    pub fee_params_json: String,
    /// Simulate only: every send stops after its dry run.
    pub dry_run: bool,
    /// LEZ blocks to wait after inclusion before the read back.
    pub confirmations: u64,
    /// `poll_transaction_status` calls before an unseen transaction is a failure (each waits).
    pub poll_tries: u32,
    pub stop: Arc<AtomicBool>,
    pub log: Log,
    pub pause: fn(Duration),
}

fn n(v: u64) -> Value {
    Value::from(v)
}

fn program_id(p: &[u8; 32]) -> AccountId {
    AccountId::new(*p)
}

/// A native refusal as the CLI words it (`RFP021-Enn …: the update does not verify natively,
/// nothing sent`).
pub fn refused(c: Code) -> Sent {
    Sent::Refused { code: Some(c.prefix()[..10].to_owned()), why: format!("{}: the update does not verify natively, nothing sent", c.prefix()) }
}

fn short(s: &str) -> String {
    lc_follower::sources::redact_text(s.trim()).chars().take(300).collect()
}

/// Where a failed dry run's call is kept, in the persistence folder.
pub const LAST_DRY_RUN: &str = "last-dry-run.sh";

/// The program's refusal of a transaction its submitter did not sign (`instruct`, RFP021-E12).
const UNSIGNED: &str = "the submitter's account must sign";

/// What [`UNSIGNED`] means when the wallet holds the operator's key.
pub const SIGNER_DROPPED: &str = "the opened wallet holds the operator's key, so lez_core dropped the signer's authorization \
     (lez_core 0.8.1, 55c5bda9, never sets a mention's authorizes flag): load a lez_core with \
     logos-execution-zone-module PR #90 (c4a403de; e.g. 5abb440364, still on LEZ v0.4.1); nothing sent";

/// The dry run's answer: `Ok(Ok(report))` when the transaction would apply, `Ok(Err(sent))` for a
/// refusal by the program or the cycle cap (nothing was sent), `Err` for anything else.
pub fn read_dry_run(reply: &str, signers: Option<u16>) -> Result<Result<DryRun, Sent>, Fail> {
    if reply.trim().is_empty() {
        return Err(Fail::new("lez_core answered nothing to the dry run (no wallet open?)"));
    }
    let v: Value = serde_json::from_str(reply).map_err(|e| Fail::new(format!("lez_core dry run: not JSON ({e})")))?;
    let v = match v.as_str() {
        Some(s) => serde_json::from_str(s).map_err(|e| Fail::new(format!("lez_core dry run: not JSON ({e})")))?,
        None => v,
    };
    let tx = v["tx_hash"].as_str().unwrap_or("");
    if !tx.is_empty() {
        // Asked for a dry run, it came back as a send: say so, and send nothing more this cycle.
        return Err(Fail::new(format!("lez_core sent transaction {tx} when a dry run was asked: look at the store before sending again")));
    }
    if v["success"].as_bool() != Some(true) {
        return Err(Fail::new(lez_failure("send_generic_public_transaction (dry run)", &short(v["error"].as_str().unwrap_or("")))));
    }
    if v["is_dry_run"].as_bool() != Some(true) {
        return Err(Fail::new("lez_core answered the dry run without a dry-run report"));
    }
    let d = &v["dry_run"];
    let num = |k: &str| d[k].as_str().and_then(|s| s.parse::<u128>().ok()).or_else(|| d[k].as_u64().map(u128::from));
    let reason = d["revert_reason"].as_str().unwrap_or("").trim();
    if reason.is_empty() {
        return Ok(Ok(DryRun { cycles: num("cycles").and_then(|c| u64::try_from(c).ok()), fee_at_head: num("fee_at_head"), report: d.clone() }));
    }
    // LEZ v0.4.1 lee/state_machine: "Execution exceeded its cycle budget of N cycles".
    if reason.contains("exceeded its cycle budget") {
        return Ok(Err(Sent::OverCap { signers, why: short(reason) }));
    }
    // The opened wallet holds the operator's key (checked before every dry run), so a program that
    // finds no signer means lez_core dropped the mention's authorization: not the update's fault.
    if reason.contains(UNSIGNED) {
        return Err(Fail::new(format!("the simulation reverted: {}: {SIGNER_DROPPED}", short(reason))));
    }
    if let Some(c) = Code::parse(reason) {
        return Ok(Err(Sent::Refused { code: Some(c.prefix()[..10].to_owned()), why: short(reason) }));
    }
    Err(Fail::new(format!("the simulation reverted: {}", short(reason))))
}

/// A real send's answer: the transaction hash, or why nothing was sent.
pub fn read_send(reply: &str) -> Result<String, Fail> {
    let v: Value = serde_json::from_str(reply.trim()).map_err(|_| Fail::new("lez_core answered the send with no JSON: whether it went in is unknown; the next cycle reads the store first"))?;
    let tx = v["tx_hash"].as_str().unwrap_or("").to_owned();
    if v["success"].as_bool() == Some(true) && !tx.is_empty() {
        return Ok(tx);
    }
    Err(Fail::new(format!("not sent: {}", lez_failure("send_generic_public_transaction", &short(v["error"].as_str().unwrap_or("it gave no transaction hash"))))))
}

/// The update as Helios reads it (the CLI's `update_info`).
pub fn update_info(bytes: &[u8], period: bool) -> Result<GenericUpdate<S>, String> {
    Ok(if period {
        GenericUpdate::from(&Update::<S>::from_ssz_bytes(bytes).map_err(|e| format!("update does not decode: {e:?}"))?)
    } else {
        GenericUpdate::from(&FinalityUpdate::<S>::from_ssz_bytes(bytes).map_err(|e| format!("finality update does not decode: {e:?}"))?)
    })
}

/// The CLI's `next_period_to_fetch`.
pub fn next_period_to_fetch(prev: &LcSummary) -> u64 {
    let store_period = prev.finalized.beacon.slot / SLOTS_PER_PERIOD;
    if prev.next_committee.is_some() { store_period + 1 } else { store_period }
}

/// Whether the wallet open in lez_core can sign for `operator`: it lists the account as one of
/// its public accounts. A wallet without the key cannot sign or pay, so nothing is sent then.
pub fn check_signer<L: LezCore + ?Sized>(lez: &L, operator: &[u8; 32]) -> Result<(), String> {
    let v = lez.list_accounts()?;
    let held = parse_account_list(&v)?;
    if held.contains(operator) {
        return Ok(());
    }
    let what = if held.is_empty() {
        "lez_core lists no public account (no wallet open, or an empty one)".to_owned()
    } else {
        format!("it holds {} other public account{}", held.len(), if held.len() == 1 { "" } else { "s" })
    };
    Err(format!("the opened wallet has no key for Public/{} ({what}): open the wallet that holds the operator account; nothing sent", codec::b58(operator)))
}

/// The CLI's `read_instance`: the config PDA (its instance id recomputed from it) and the store.
pub fn read_instance<L: LezCore>(chain: &LezChain<L>) -> Result<(InstanceConfig, LcSummary), Fail> {
    let program = program_id(&chain.program);
    let id = chain.instance;
    let c = chain.state(&codec::config_address(&chain.program, &id), &chain.program)?.unwrap_or_default();
    if c.is_empty() {
        return Err(Fail::new(format!("no instance 0x{} under program {}", codec::hex(&id), codec::b58(&chain.program))));
    }
    let config: InstanceConfig = borsh::from_slice(&c).map_err(|e| Fail::new(format!("config state: {e}")))?;
    if instance_id(&program, &config) != id {
        return Err(Fail::new("the config at the instance's address hashes to another id"));
    }
    let s = chain.state(&codec::store_address(&chain.program, &id), &chain.program)?.unwrap_or_default();
    let store: LcSummary = borsh::from_slice(&s).map_err(|e| Fail::new(format!("store state: {e}")))?;
    Ok((config, store))
}

impl<L: LezCore, B: BeaconCalls> ModuleSubmitter<L, B> {
    fn program(&self) -> AccountId {
        program_id(&self.chain.program)
    }

    fn event(&self, level: &str, event: &str, fields: &[(&str, Value)]) {
        self.log.event(level, event, fields);
    }

    /// The `verified` step: `eth_attest::check` passed on this transaction's update (logged
    /// before any dry run or send).
    fn verified(&self, p: &Prepared) {
        let d = &p.detail;
        self.event(
            "info",
            "verified",
            &[
                ("step", p.what.into()),
                ("kind", p.what.into()),
                ("check", d["check"].clone()),
                ("finalized_slot", d["next_slot"].clone()),
                ("signature_slot", d["signature_slot"].clone()),
                ("signers", d["signers"].clone()),
                ("committee_period", d["committee_period"].clone()),
                ("message_bytes", p.tx.message.len().into()),
                ("detail", d.clone()),
            ],
        );
    }

    /// Before any send, dry or real: the opened wallet must hold the operator's key.
    fn signer(&self) -> Result<(), Fail> {
        check_signer(self.chain.lez.as_ref(), &self.operator).map_err(Fail::new)
    }

    /// The CLI's `read_instance` ([`read_instance`]).
    pub fn read_instance(&self) -> Result<(InstanceConfig, LcSummary), Fail> {
        read_instance(&self.chain)
    }

    /// The CLI's `committee`: by commitment, from the cache, else the checkpoint's bootstrap,
    /// else the period updates p-1 and p (each carries its next committee).
    fn committee(&self, config: &InstanceConfig, store: &LcSummary, want: [u8; 32]) -> Result<Vec<u8>, Fail> {
        let file = self.committees.join(format!("{}.ssz", codec::hex(&want)));
        if let Ok(b) = std::fs::read(&file) {
            if committee_hash(&b) == want {
                return Ok(b);
            }
        }
        let period = store.finalized.beacon.slot / SLOTS_PER_PERIOD;
        let mut tried = Vec::new();
        match self.beacon.bootstrap_committee_ssz(&config.checkpoint) {
            Ok(c) if committee_hash(&c) == want => {
                self.save_committee(&c);
                return Ok(c);
            }
            Ok(_) => tried.push("the checkpoint's bootstrap".to_owned()),
            Err(e) => tried.push(format!("the checkpoint's bootstrap ({})", e.what)),
        }
        for p in [period.saturating_sub(1), period] {
            match self.beacon.period_next_committee_ssz(p) {
                Ok(c) if committee_hash(&c) == want => {
                    self.save_committee(&c);
                    return Ok(c);
                }
                Ok(_) => tried.push(format!("the period-{p} update")),
                Err(e) => tried.push(format!("the period-{p} update ({})", e.what)),
            }
        }
        Err(Fail::new(format!("no committee with commitment 0x{} found (tried {})", codec::hex(&want), tried.join(", "))))
    }

    fn save_committee(&self, c: &[u8]) {
        let _ = std::fs::create_dir_all(&self.committees);
        let _ = std::fs::write(self.committees.join(format!("{}.ssz", codec::hex(&committee_hash(c)))), c);
    }

    /// Steps 1 to 4 and the message: `Ok(Err(sent))` when it stops before any send (not newer,
    /// no committee for that period, the native check refused, no job to close).
    pub fn prepare(&self, step: Step<'_>) -> Result<Result<Prepared, Sent>, Fail> {
        let program = self.program();
        let id = self.chain.instance;
        let signer = program_id(&self.operator);
        if let Step::Close(jid) = step {
            let job = job_address(&program, &jid);
            let state = self.chain.state(job.value(), &self.chain.program)?.unwrap_or_default();
            if state.is_empty() {
                return Ok(Err(Sent::Refused { code: None, why: format!("no job 0x{} (PDA {job}): nothing sent", codec::hex(&jid)) }));
            }
            let tx = crate::wire::close_job(&program, &id, &signer, jid).map_err(Fail::new)?;
            return Ok(Ok(Prepared { what: "close", tx, after: After::JobClosed(*job.value()), signers: None, prev: None, detail: json!({"job": format!("0x{}", codec::hex(&jid)), "job_pda": job.to_string(), "check": "none (a close carries no Ethereum data)"}) }));
        }
        let (config, prev) = self.read_instance()?;
        let period = !matches!(step, Step::Finality);
        let store_period = prev.finalized.beacon.slot / SLOTS_PER_PERIOD;
        let bytes = match step {
            Step::Finish(dir) => std::fs::read(dir.join("update.ssz")).map_err(|e| Fail::new(format!("{}: {e}", dir.join("update.ssz").display())))?,
            Step::Begin(_) => self.beacon.period_update_ssz(next_period_to_fetch(&prev))?,
            Step::Finality => self.beacon.finality_update_ssz()?,
            Step::Close(_) => unreachable!(),
        };
        let g = update_info(&bytes, period).map_err(Fail::new)?;
        if !period {
            let fin = g.finalized_header.as_ref().map_or(0, |h| h.beacon().slot);
            if fin <= prev.finalized.beacon.slot {
                return Ok(Err(Sent::Refused {
                    code: None,
                    why: format!("not newer: the beacon node's finality update finalizes slot {fin}, not after the store's {}: wait for the next epoch (6.4 min) and retry", prev.finalized.beacon.slot),
                }));
            }
        }
        // The signing committee, as Helios selects it: by the signature slot's period.
        let sig_period = g.signature_slot / SLOTS_PER_PERIOD;
        let want = if sig_period == store_period {
            prev.current_committee
        } else {
            match prev.next_committee {
                Some(c) => c,
                None => {
                    return Ok(Err(Sent::Refused {
                        code: Some("RFP021-E03".into()),
                        why: format!("RFP021-E03 handoff not verified: signed in period {sig_period}, but the store does not know its next committee (send the period-{store_period} update first): nothing sent"),
                    }))
                }
            }
        };
        let committee_ssz = self.committee(&config, &prev, want)?;
        let bits = eth_attest::public::update_bits(&bytes, period).map_err(Fail::new)?;
        let keys = eth_attest::public::key_witnesses(&committee_ssz, &bits).map_err(Fail::new)?;
        let signers = u16::try_from(bits.iter().filter(|b| **b).count()).ok();
        if let Step::Begin(dir) = step {
            // the CLI's --save-dir: the engine finds the job by update.ssz (R5)
            std::fs::create_dir_all(dir).map_err(|e| Fail::new(format!("{}: {e}", dir.display())))?;
            std::fs::write(dir.join("update.kind"), "period").map_err(|e| Fail::new(e.to_string()))?;
            std::fs::write(dir.join("update.ssz"), &bytes).map_err(|e| Fail::new(e.to_string()))?;
            std::fs::write(dir.join("prev.borsh.hex"), codec::hex(&borsh::to_vec(&prev).map_err(|e| Fail::new(e.to_string()))?)).map_err(|e| Fail::new(e.to_string()))?;
            self.save_committee(&committee_ssz);
        }
        let detail = |next: &LcSummary| {
            json!({"signature_slot": n(g.signature_slot), "signers": signers, "committee": if want == prev.current_committee { "current" } else { "next" },
                   "committee_period": n(sig_period), "check": if period { "eth_attest::check::period_begin + period_finish" } else { "eth_attest::check::finality_public" },
                   "store_slot": n(prev.finalized.beacon.slot), "next_slot": n(next.finalized.beacon.slot), "next_committee_known": next.next_committee.is_some()})
        };
        if !period {
            let v = match check::finality_public(&program, &config, &prev, &committee_ssz, &keys, &bytes) {
                Ok(v) => v,
                Err(c) => return Ok(Err(refused(c))),
            };
            let d = detail(&v.next);
            let next = v.next.clone();
            let tx = crate::wire::update_public(&program, &id, &signer, config, prev.clone(), committee_ssz, keys, bytes, &next).map_err(Fail::new)?;
            return Ok(Ok(Prepared { what: "finality", tx, after: After::Store(Box::new(next)), signers, prev: Some(prev), detail: d }));
        }
        let job = match check::period_begin(&program, &config, &prev, &bytes) {
            Ok(j) => j,
            Err(c) => return Ok(Err(refused(c))),
        };
        if let Err(c) = check::period_finish(&job, &committee_ssz, &keys) {
            return Ok(Err(refused(c)));
        }
        let jid = eth_attest_core::job_id(&job.prev, &job.update_digest);
        let job_pda = job_address(&program, &jid);
        let mut d = detail(&job.next);
        d["job"] = format!("0x{}", codec::hex(&jid)).into();
        d["job_pda"] = job_pda.to_string().into();
        match step {
            Step::Begin(_) => {
                let tx = crate::wire::period_begin(&program, &id, &signer, &job_pda, config, prev.clone(), bytes).map_err(Fail::new)?;
                Ok(Ok(Prepared { what: "period begin", tx, after: After::JobOpen(*job_pda.value()), signers, prev: Some(prev), detail: d }))
            }
            _ => {
                let next = job.next.clone();
                let tx = crate::wire::period_finish(&program, &id, &signer, &job_pda, job, committee_ssz, keys).map_err(Fail::new)?;
                Ok(Ok(Prepared { what: "period finish", tx, after: After::Store(Box::new(next)), signers, prev: Some(prev), detail: d }))
            }
        }
    }

    fn with_fees(&self, tx: &PublicTx) -> PublicTx {
        PublicTx { fee_params_json: self.fee_params_json.clone(), ..tx.clone() }
    }

    /// Step 5: the dry run. When it fails, the call goes to `<persistence>/last-dry-run.sh` as
    /// one `logosctl` line, to run by hand.
    pub fn dry(&self, p: &Prepared) -> Result<Result<DryRun, Sent>, Fail> {
        let tx = self.with_fees(&p.tx);
        let out = self
            .chain
            .lez
            .send_generic_public_transaction(&tx, true)
            .map_err(|e| Fail::new(format!("lez_core dry run: {}", short(&e))))
            .and_then(|r| read_dry_run(&r, p.signers));
        out.map_err(|mut f| {
            if let Some(path) = self.replay(&tx) {
                f.what = format!("{}; the call, to run by hand: sh {}", f.what, path.display());
            }
            f
        })
    }

    /// `tx`'s dry run as a `logosctl` line in `<persistence>/last-dry-run.sh` (mode 600; account
    /// ids, the message and fee parameters only, nothing secret).
    fn replay(&self, tx: &PublicTx) -> Option<PathBuf> {
        let path = self.committees.parent()?.join(LAST_DRY_RUN);
        let text = format!("#!/bin/sh\n# The module's last failed dry run, as lez_core was called.\n{}\n", tx.lez_args(true).logosctl());
        crate::job::private_write(&path, text.as_bytes()).ok()?;
        Some(path)
    }

    /// Prepare and dry-run, never send: what `lc_run_once` reports while `dry_run` is on.
    pub fn simulate(&self, step: Step<'_>) -> Result<Value, Fail> {
        let p = match self.prepare(step)? {
            Ok(p) => p,
            Err(sent) => return Ok(json!({"outcome": "refused_before_sending", "sent": sent_json(&sent)})),
        };
        self.verified(&p);
        self.signer()?;
        let base = json!({"step": p.what, "detail": p.detail, "message_bytes": p.tx.message.len(), "accounts": p.tx.accounts.iter().map(|m| codec::b58(&m.account)).collect::<Vec<_>>()});
        let mut out = base;
        match self.dry(&p)? {
            Ok(d) => {
                out["outcome"] = "would_apply".into();
                out["cycles"] = d.cycles.into();
                out["fee_at_head"] = d.fee_at_head.map(|f| f.to_string()).into();
            }
            Err(sent) => {
                out["outcome"] = "refused_by_simulation".into();
                out["sent"] = sent_json(&sent);
            }
        }
        Ok(out)
    }

    fn balance(&self) -> Option<u128> {
        self.chain.balance(&self.operator).ok()
    }

    /// Steps 1 to 6.
    pub fn send(&self, step: Step<'_>) -> Result<Sent, Fail> {
        let p = match self.prepare(step)? {
            Ok(p) => p,
            Err(sent) => {
                self.event("info", "not_sent", &[("step", step_name(step).into()), ("sent", sent_json(&sent))]);
                return Ok(sent);
            }
        };
        self.verified(&p);
        self.signer()?;
        let d = match self.dry(&p)? {
            Ok(d) => d,
            Err(sent) => return Ok(sent),
        };
        self.event("info", "simulated", &[("step", p.what.into()), ("cycles", d.cycles.into()), ("fee_at_head", d.fee_at_head.map(|f| f.to_string()).into())]);
        if self.dry_run {
            return Ok(Sent::Refused { code: None, why: format!("dry run: {} verified and simulated, nothing sent (dry_run is on)", p.what) });
        }
        if self.stop.load(Ordering::SeqCst) {
            return Err(Fail::new("the module is stopping: nothing sent"));
        }
        let before = self.balance();
        let r = self.chain.lez.send_generic_public_transaction(&self.with_fees(&p.tx), false).map_err(|e| Fail::new(format!("lez_core send ({}): whether it went in is unknown; the next cycle reads the store first", short(&e))))?;
        let tx = read_send(&r)?;
        self.event("info", "submitted", &[("step", p.what.into()), ("tx", tx.as_str().into())]);
        self.confirm(&p, tx, before)
    }

    fn included(&self, tx: &str) -> bool {
        for _ in 0..self.poll_tries.max(1) {
            match self.chain.lez.poll_transaction_status(tx) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(e) => self.event("warn", "poll", &[("tx", tx.into()), ("why", short(&e).into())]),
            }
            if self.stop.load(Ordering::SeqCst) {
                return false;
            }
            (self.pause)(Duration::from_secs(2));
        }
        false
    }

    /// Step 6: inclusion, `confirmations` more blocks, the read back.
    fn confirm(&self, p: &Prepared, tx: String, before: Option<u128>) -> Result<Sent, Fail> {
        if !self.included(&tx) {
            return Err(Fail::new(format!("{} transaction {tx} was submitted but not seen included: the next cycle reads the store before sending again", p.what)));
        }
        if self.confirmations > 0 {
            if let Ok(h0) = self.chain.lez.current_block_height() {
                for _ in 0..(self.confirmations * 15).max(1) {
                    match self.chain.lez.current_block_height() {
                        Ok(h) if h >= h0 + self.confirmations as i64 => break,
                        _ if self.stop.load(Ordering::SeqCst) => break,
                        _ => (self.pause)(Duration::from_secs(2)),
                    }
                }
            }
        }
        let fee = before.zip(self.balance()).and_then(|(b, a)| b.checked_sub(a));
        let applied = Sent::Applied { tx: Some(tx.clone()), block: None, fee };
        match &p.after {
            After::Store(next) => {
                let (_, now) = self.read_instance()?;
                if now == **next {
                    return Ok(applied);
                }
                if p.prev.as_ref() == Some(&now) {
                    return Ok(Sent::Reverted { tx: Some(tx), block: None });
                }
                Err(Fail::new(format!("{} transaction {tx} was included, but the store on chain is not the summary verified here", p.what)))
            }
            After::JobOpen(pda) => match self.chain.state(pda, &self.chain.program)? {
                Some(s) if s.first() == Some(&0) => Ok(applied),
                _ => Ok(Sent::Reverted { tx: Some(tx), block: None }),
            },
            After::JobClosed(pda) => match self.chain.state(pda, &self.chain.program)? {
                None => Ok(applied),
                Some(s) if s.is_empty() => Ok(applied),
                Some(_) => Ok(Sent::Reverted { tx: Some(tx), block: None }),
            },
        }
    }
}

fn step_name(s: Step<'_>) -> &'static str {
    match s {
        Step::Finality => "finality",
        Step::Begin(_) => "period begin",
        Step::Finish(_) => "period finish",
        Step::Close(_) => "close",
    }
}

pub fn sent_json(s: &Sent) -> Value {
    match s {
        Sent::Applied { tx, block, fee } => json!({"applied": {"tx": tx, "block": block, "fee": fee.map(|f| f.to_string())}}),
        Sent::Refused { code, why } => json!({"refused": {"code": code, "why": why}}),
        Sent::Reverted { tx, block } => json!({"reverted": {"tx": tx, "block": block}}),
        Sent::OverCap { signers, why } => json!({"over_cap": {"signers": signers, "why": why}}),
    }
}

impl<L: LezCore, B: BeaconCalls> Submitter for ModuleSubmitter<L, B> {
    fn finality(&mut self) -> Result<Sent, Fail> {
        self.send(Step::Finality)
    }
    fn period_begin(&mut self, dir: &Path) -> Result<Sent, Fail> {
        self.send(Step::Begin(dir))
    }
    fn period_finish(&mut self, dir: &Path) -> Result<Sent, Fail> {
        self.send(Step::Finish(dir))
    }
    fn close_job(&mut self, job_id: &[u8; 32]) -> Result<Sent, Fail> {
        self.send(Step::Close(*job_id))
    }
}
