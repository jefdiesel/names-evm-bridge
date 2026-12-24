// SPDX-License-Identifier: MIT OR Apache-2.0
//! One follower cycle: read the chain and Ethereum, decide (plan.rs), wait out the deferral, read
//! again right before sending (R9), send one step, and say when to look again. The chain is the
//! only state that matters (R4): a restarted follower decides from the store as it finds it. The
//! one thing kept on disk is the update a period job was begun with (R5: a restart finishes that
//! job instead of beginning another), and even that is checked against the job PDA on chain.
//!
//! The public-only rules of `public-demo/prove/lc-handoff.sh` live here and in `plan.rs`:
//! - the period gate (`plan::period_gate`): `MIN_SIGNERS` with the wait until the period's last
//!   `PERIOD_MARGIN_HOURS`, and no new Begin after a Finish over the cycle cap until Ethereum's best
//!   update has more signers (`<jobs>/capped-p<P>` holds that Finish's signers, as lc-handoff's
//!   run `capped-pP`);
//! - each period job this follower opened or finished is closed once it can be (`attest
//!   close-job`; `<jobs>/open-jobs`, as lc-handoff's run `open-jobs`): a Done job at once, an open
//!   one once the store has moved; a failed close is retried, and never stops the follower;
//! - a finality update over the cycle cap sends nothing and is tried again an epoch later, without
//!   counting as a failure;
//! - the tiered weak-subjectivity alarm (`plan::alarm_level`) in the log and the status.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::codec::{self, job_state, InstanceConfig, Job, Store};
use crate::plan::{self, Decision, Finality, Policy, Step};
use crate::status::{Log, Status};

/// A failed read or send. `retry_after_s`: an endpoint's rate-limit hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fail {
    pub what: String,
    pub retry_after_s: Option<u64>,
}

impl Fail {
    pub fn new(what: impl Into<String>) -> Self {
        Self { what: what.into(), retry_after_s: None }
    }
}

/// The LEZ side, read only.
pub trait Chain {
    /// The actor state `program` keeps in `account` (None: no such state).
    fn state(&self, account: &[u8; 32], program: &[u8; 32]) -> Result<Option<Vec<u8>>, Fail>;
    fn balance(&self, account: &[u8; 32]) -> Result<u128, Fail>;
}

/// Ethereum, read only (the Logos beacon module, or a beacon API directly).
pub trait Beacon {
    fn finality(&self) -> Result<Finality, Fail>;
    fn describe(&self) -> String;
    /// The signers (of 512) of Ethereum's best light-client update for `period`
    /// (`/eth/v1/beacon/light_client/updates?start_period=<period>&count=1`). None: the source
    /// cannot say (the period gate then lets a Begin go below `MIN_SIGNERS`, and keeps waiting
    /// after a Finish over the cap).
    fn best_update_signers(&self, _period: u64) -> Result<Option<u16>, Fail> {
        Ok(None)
    }
}

/// What a send did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    /// Applied in a block (`tx`, `block`, `fee` when the CLI reported them).
    Applied { tx: Option<String>, block: Option<u64>, fee: Option<u128> },
    /// Refused before sending (native check or simulation): nothing spent. `code` is the
    /// program's `RFP021-Enn` tag when the refusal carried one.
    Refused { code: Option<String>, why: String },
    /// Included but reverted: the fee was paid and nothing changed (a race lost, most often).
    Reverted { tx: Option<String>, block: Option<u64> },
    /// Refused before sending because the transaction exceeds LEZ's cycle cap per transaction
    /// (10,000,000; "Execution exceeded its cycle budget"): too few signers for a public update.
    /// `signers`: the CLI's "N/512 signers" line. Nothing spent.
    OverCap { signers: Option<u16>, why: String },
}

/// Sends through the `lez-bridge` CLI (or a stand-in in tests).
pub trait Submitter {
    fn finality(&mut self) -> Result<Sent, Fail>;
    /// `PeriodBegin`; the CLI saves the update it used into `dir` (`update.ssz`).
    fn period_begin(&mut self, dir: &Path) -> Result<Sent, Fail>;
    /// `PeriodFinish` for the update saved in `dir`.
    fn period_finish(&mut self, dir: &Path) -> Result<Sent, Fail>;
    /// `CloseJob` for this job id (`attest close-job`). A job the chain does not hold comes back as
    /// `Refused { why: "no job …" }`.
    fn close_job(&mut self, job_id: &[u8; 32]) -> Result<Sent, Fail>;
}

pub trait Clock {
    fn now_ms(&self) -> u64;
}

pub struct Ids {
    pub program: [u8; 32],
    pub instance: [u8; 32],
    pub operator: [u8; 32],
}

pub struct Follower<C: Chain, B: Beacon, S: Submitter, K: Clock> {
    pub ids: Ids,
    pub chain: C,
    pub beacon: B,
    pub submit: S,
    pub clock: K,
    pub policy: Policy,
    pub max_defer_s: u64,
    pub poll_s: u64,
    /// Where period jobs keep the update they began with (`<state>/jobs`).
    pub jobs_dir: PathBuf,
    pub status: Status,
    pub log: Log,
    deferrals: HashMap<String, u64>,
    failures: u32,
    config: Option<InstanceConfig>,
    /// Ethereum's best-update signers per period, with when they were read (cached `SIGNERS_TTL_MS`).
    signers: HashMap<u64, (u64, Option<u16>)>,
    /// A finality update over the cycle cap: (the store slot it was tried on, not again before).
    finality_capped: Option<(u64, u64)>,
    /// Open-jobs entries whose close failed: not tried again before this time.
    close_retry: HashMap<[u8; 32], u64>,
    /// The last period-gate and alarm messages logged (logged again only when they change).
    last_gate: String,
    last_alarm: &'static str,
}

/// How long a best-update signer count is reused before it is read again.
pub const SIGNERS_TTL_MS: u64 = 600_000;
/// After a finality update over the cycle cap: one epoch (a new finality update, other signers).
pub const EPOCH_MS: u64 = 32 * 12 * 1000;
/// After a failed close: try that job again no sooner than this.
pub const CLOSE_RETRY_MS: u64 = 300_000;

/// After a cycle that sent nothing new (a skip, a stale refusal): look again no sooner than this.
/// Only an applied send is followed at once (catch-up, Begin then Finish).
pub const QUIET_MS: u64 = 30_000;

/// What the main loop does after a cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    At(u64),
    Stop(String),
}

impl<C: Chain, B: Beacon, S: Submitter, K: Clock> Follower<C, B, S, K> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(ids: Ids, chain: C, beacon: B, submit: S, clock: K, policy: Policy, max_defer_s: u64, poll_s: u64, jobs_dir: PathBuf, status: Status, log: Log) -> Self {
        Self {
            ids,
            chain,
            beacon,
            submit,
            clock,
            policy,
            max_defer_s,
            poll_s,
            jobs_dir,
            status,
            log,
            deferrals: HashMap::new(),
            failures: 0,
            config: None,
            signers: HashMap::new(),
            finality_capped: None,
            close_retry: HashMap::new(),
            last_gate: String::new(),
            last_alarm: "ok",
        }
    }

    fn read_store(&self) -> Result<(Vec<u8>, Store), Fail> {
        let addr = codec::store_address(&self.ids.program, &self.ids.instance);
        let raw = self.chain.state(&addr, &self.ids.program)?.ok_or_else(|| Fail::new(format!("no store at {} for this program and instance", codec::b58(&addr))))?;
        let s = Store::decode(&raw).map_err(|e| Fail::new(format!("the store does not decode: {e}")))?;
        if s.instance_id != self.ids.instance {
            return Err(Fail::new("the store belongs to another instance"));
        }
        Ok((raw, s))
    }

    fn read_config(&mut self) -> Result<InstanceConfig, Fail> {
        if let Some(c) = &self.config {
            return Ok(c.clone()); // write-once on chain (F13): read once per process
        }
        let addr = codec::config_address(&self.ids.program, &self.ids.instance);
        let raw = self.chain.state(&addr, &self.ids.program)?.ok_or_else(|| Fail::new("no config for this instance"))?;
        let c = InstanceConfig::decode(&raw).map_err(|e| Fail::new(format!("the config does not decode: {e}")))?;
        self.config = Some(c.clone());
        Ok(c)
    }

    fn failed(&mut self, f: Fail) -> Next {
        self.failures += 1;
        let wait = plan::backoff_s(self.failures, f.retry_after_s);
        self.log.event("warn", "backoff", &[("why", f.what.as_str().into()), ("failures", self.failures.into()), ("wait_s", wait.into())]);
        self.status.set_state("backoff", Some(&f.what));
        Next::At(self.clock.now_ms() + wait * 1000)
    }

    /// One cycle. Never sends more than one step without reading the chain again.
    pub fn cycle(&mut self) -> Next {
        match self.cycle_inner() {
            Ok(n) => {
                self.failures = 0;
                n
            }
            Err(f) => self.failed(f),
        }
    }

    fn cycle_inner(&mut self) -> Result<Next, Fail> {
        let config = self.read_config()?;
        let (raw, store) = self.read_store()?;
        let eth = self.beacon.finality()?;
        let balance = self.chain.balance(&self.ids.operator)?;
        let now = self.clock.now_ms();
        self.status.observe(&store, eth, balance, now);
        self.alarm(&config, &store, now);
        let poll = now + self.poll_s * 1000;
        let mut decision = plan::decide(&store, &config, eth, balance, now, &self.policy);
        if let Decision::Stop { why } = decision {
            self.log.event("error", "stop", &[("why", why.as_str().into())]);
            self.status.set_state("stopped", Some(&why));
            return Ok(Next::Stop(why));
        }
        // lc-handoff.sh closes the period jobs it is done with right after its floor check.
        self.close_jobs(&raw);
        // The period gate (public only): a Begin goes out only when its Finish can land. A Begin
        // already in (open on this store, not dropped) is finished first, as lc-handoff.sh's
        // pending-period step comes before its gate: a Finish that cannot land fails its
        // simulation, and nothing is sent.
        let pending = match decision {
            Decision::Do(Step::Period { period }) => self.pending_job(&raw, period)?,
            _ => false,
        };
        let gated = match decision {
            Decision::Do(Step::Period { period }) if !pending => Some(period),
            _ => None,
        };
        if let Some(period) = gated {
            if let plan::Gate::Wait { why, needs_look } = self.gate(period, &config, now) {
                if self.last_gate != why {
                    self.log.event(if needs_look { "error" } else { "info" }, "period_wait", &[("period", period.into()), ("why", why.as_str().into())]);
                    self.last_gate = why.clone();
                }
                self.status.set_gate(Some(&why), needs_look);
                // A finality update signed in the store's own period is still accepted while its next
                // committee is unknown (UpdatePublic): keep the store's finality moving meanwhile.
                let own = store.next_committee.is_none() && eth.signature_slot / codec::SLOTS_PER_PERIOD == store.period();
                decision = match own.then(|| plan::finality_step(&store, &config, eth, &self.policy)) {
                    Some(d @ Decision::Do(_)) => d,
                    Some(Decision::Idle { why: f, until_ms }) => Decision::Idle { why: format!("{why}; {f}"), until_ms },
                    _ => Decision::Idle { why, until_ms: None },
                };
            } else {
                self.status.set_gate(None, false);
                self.last_gate.clear();
            }
        } else {
            self.status.set_gate(None, false);
        }
        // A finality update over the cycle cap is tried again an epoch later (other signers).
        if let Decision::Do(Step::Finality { .. }) = decision {
            if let Some((slot, until)) = self.finality_capped {
                if slot == store.slot && now < until {
                    decision = Decision::Idle { why: format!("the last finality update was over the cycle cap; the next try is at {}", crate::status::utc(until)), until_ms: Some(until) };
                } else {
                    self.finality_capped = None;
                }
            }
        }
        let step = match decision {
            Decision::Stop { .. } => unreachable!("handled above"),
            Decision::Idle { why, until_ms } => {
                self.status.set_state("following", Some(&why));
                self.status.set_pending(None, None);
                return Ok(Next::At(until_ms.map_or(poll, |u| u.clamp(now + 30_000, poll))));
            }
            Decision::Do(step) => step,
        };
        // R10: wait out this update's deferral before the first attempt.
        let target = step.target();
        let at = *self.deferrals.entry(target.clone()).or_insert_with(|| now + 1000 * plan::deferral_s(&self.ids.operator, &self.ids.instance, &target, self.max_defer_s));
        self.deferrals.retain(|k, _| *k == target);
        if now < at {
            self.status.set_state("deferring", Some(&format!("{target}: deferred until {at} ms (R10)")));
            self.status.set_pending(Some(&target), Some(at));
            self.log.event("info", "defer", &[("target", target.as_str().into()), ("until_ms", at.into())]);
            return Ok(Next::At(at.min(poll)));
        }
        self.status.set_pending(Some(&target), None);
        match step {
            Step::Finality { target_slot, .. } => self.finality(&raw, &store, target_slot),
            Step::Period { period } => self.period(&raw, &store, period),
        }
    }

    /// The tiered weak-subjectivity alarm (lc-handoff.sh `alarm_check`): in the status every cycle,
    /// in the log when its level changes.
    fn alarm(&mut self, config: &InstanceConfig, store: &Store, now: u64) {
        let Some(deadline) = config.ws_deadline_ms(store.slot) else { return };
        let hours = (i128::from(deadline) - i128::from(now)) as f64 / 3_600_000.0;
        let level = plan::alarm_level(hours, &self.policy.alarm_hours);
        self.status.set_alarm(level, hours);
        if level != self.last_alarm {
            let sev = match level {
                "ok" => "info",
                "warn" => "warn",
                _ => "error",
            };
            self.log.event(sev, "alarm", &[("level", level.into()), ("hours_left", format!("{hours:.1}").into()), ("store_slot", store.slot.into())]);
            self.last_alarm = level;
        }
    }

    /// Ethereum's best-update signers for `period`, cached; a failed read is "unknown", not a failure.
    fn best_signers(&mut self, period: u64, now: u64) -> Option<u16> {
        if let Some((at, n)) = self.signers.get(&period) {
            if now < at + SIGNERS_TTL_MS {
                return *n;
            }
        }
        match self.beacon.best_update_signers(period) {
            Ok(n) => {
                self.signers.retain(|p, _| *p + 1 >= period);
                self.signers.insert(period, (now, n));
                n
            }
            Err(f) => {
                // A failed read (a 429, a node down) keeps the last count read for this period, with
                // its old time so the next cycle asks again: a count only rises within a period.
                // Unknown only when none was ever read (lc-handoff.sh: an unknown count does not wait).
                self.log.event("warn", "signers", &[("period", period.into()), ("why", f.what.as_str().into())]);
                self.signers.get(&period).and_then(|(_, n)| *n)
            }
        }
    }

    /// A Begin of this period already in on chain for this store, from this state folder, whose job
    /// was not dropped (open-jobs): its Finish is next, whatever the gate says.
    fn pending_job(&self, raw: &[u8], period: u64) -> Result<bool, Fail> {
        let dir = self.job_dir(raw, period);
        let Some(id) = self.job_id_of(&dir, Some(raw)) else { return Ok(false) };
        if self.open_jobs().contains(&id) {
            return Ok(false);
        }
        Ok(self.job_on_chain(raw, &dir)? == Some(Job::OpenOnStore))
    }

    fn capped_file(&self, period: u64) -> PathBuf {
        self.jobs_dir.join(format!("capped-p{period}"))
    }

    /// The signers of this period's update whose public Finish was over the cap, if one was.
    pub fn capped_at(&self, period: u64) -> Option<u16> {
        std::fs::read_to_string(self.capped_file(period)).ok().and_then(|t| t.trim().parse().ok())
    }

    fn gate(&mut self, period: u64, config: &InstanceConfig, now: u64) -> plan::Gate {
        let capped = self.capped_at(period);
        let best = self.best_signers(period, now);
        plan::period_gate(period, best, capped, now, config, &self.policy)
    }

    /// R9: right before a send, the store must still be the one this step was planned on.
    fn still_needed(&mut self, raw: &[u8], what: &str) -> Result<bool, Fail> {
        let (now_raw, now) = self.read_store()?;
        if now_raw == raw {
            return Ok(true);
        }
        self.status.count("skipped_other");
        self.log.event("info", "skip", &[("step", what.into()), ("why", "another party advanced the store since this step was planned (R9)".into()), ("store_slot", now.slot.into())]);
        Ok(false)
    }

    fn after_send(&mut self, what: &str, raw: &[u8], sent: Sent) -> Result<Next, Fail> {
        let now = self.clock.now_ms();
        match sent {
            Sent::Applied { tx, block, fee } => {
                self.status.count("submitted");
                self.status.last_tx(what, tx.as_deref(), block, fee, now);
                let (after, s) = self.read_store()?;
                let prev_slot = Store::decode(raw).map(|p| p.slot).unwrap_or(0);
                // the slots let anyone compute latency from the log alone (README, R10)
                self.log.event("info", "applied", &[("step", what.into()), ("tx", tx.clone().unwrap_or_default().into()), ("block", block.map_or(serde_json::Value::Null, Into::into)), ("fee", fee.map_or(serde_json::Value::Null, |f| f.to_string().into())), ("store_slot_before", prev_slot.into()), ("store_slot", s.slot.into()), ("updates", s.updates.into())]);
                if after == raw && !what.ends_with("begin") {
                    let why = format!("{what} was applied but the store did not move (slot {}): look before sending more", s.slot);
                    self.status.set_state("stopped", Some(&why));
                    return Ok(Next::Stop(why));
                }
                // Catch-up and the second half of a period update follow at once (each still deferred).
                Ok(Next::At(now))
            }
            Sent::Reverted { tx, block } => {
                self.status.count("reverted");
                self.log.event("warn", "reverted", &[("step", what.into()), ("tx", tx.unwrap_or_default().into()), ("block", block.map_or(serde_json::Value::Null, Into::into))]);
                let (after, s) = self.read_store()?;
                if after == raw {
                    let why = format!("{what} reverted on chain and the store did not move (slot {}): look before sending more", s.slot);
                    self.status.set_state("stopped", Some(&why));
                    return Ok(Next::Stop(why));
                }
                Ok(Next::At(now + QUIET_MS)) // another party's update landed first
            }
            Sent::OverCap { signers, why } => {
                self.status.count("over_cap");
                self.log.event("warn", "over_cap", &[("step", what.into()), ("signers", signers.map_or(serde_json::Value::Null, Into::into)), ("why", why.as_str().into())]);
                Err(Fail::new(format!("{what} over the cycle cap ({}/512 signers): {why}", signers.map_or("?".into(), |n| n.to_string()))))
            }
            Sent::Refused { code, why } => {
                if code.is_none() && why.starts_with("not newer") {
                    // The CLI's own fetch found nothing newer than the store. If the store did not
                    // move, nobody else applied anything: the beacon API the CLI fetches from is
                    // behind the source that decided (another API, or the Logos module). Back off.
                    let (after, _) = self.read_store()?;
                    if after == raw {
                        self.log.event("warn", "source_behind", &[("step", what.into()), ("why", why.as_str().into())]);
                        return Err(Fail::new(format!("{what}: the beacon API the CLI fetches the update from is behind the source that decided ({why})")));
                    }
                }
                let stale = matches!(code.as_deref(), Some("RFP021-E09" | "RFP021-E10")) || why.starts_with("not newer");
                self.status.count(if stale { "skipped_other" } else { "refused" });
                self.log.event(if stale { "info" } else { "warn" }, "refused", &[("step", what.into()), ("code", code.clone().unwrap_or_default().into()), ("why", why.as_str().into())]);
                if stale {
                    return Ok(Next::At(now + QUIET_MS)); // someone else applied it: look again soon
                }
                Err(Fail::new(format!("{what} refused: {}{why}", code.map(|c| c + " ").unwrap_or_default())))
            }
        }
    }

    fn finality(&mut self, raw: &[u8], _store: &Store, target_slot: u64) -> Result<Next, Fail> {
        if !self.still_needed(raw, "finality")? {
            return Ok(Next::At(self.clock.now_ms() + QUIET_MS));
        }
        self.status.set_state("submitting", Some(&format!("finality update to slot {target_slot}")));
        let sent = self.submit.finality()?;
        if let Sent::OverCap { signers, why } = &sent {
            // lc-handoff.sh: "no finality update", and the next attempt tries a later one. Not a
            // failure (no backoff): a later finality update has other signers.
            let now = self.clock.now_ms();
            let slot = Store::decode(raw).map(|s| s.slot).unwrap_or(0);
            self.finality_capped = Some((slot, now + EPOCH_MS));
            self.status.count("over_cap");
            let n = signers.map_or("?".into(), |n| n.to_string());
            self.log.event("warn", "over_cap", &[("step", "finality".into()), ("signers", signers.map_or(serde_json::Value::Null, Into::into)), ("why", why.as_str().into())]);
            self.status.set_state("following", Some(&format!("no finality update: over the cycle cap ({n}/512 signers); a later one is tried in an epoch")));
            return Ok(Next::At(now + EPOCH_MS.min(self.poll_s * 1000)));
        }
        self.after_send("finality", raw, sent)
    }

    /// The journal directory of a period job: one per (period, store state).
    pub fn job_dir(&self, raw: &[u8], period: u64) -> PathBuf {
        self.jobs_dir.join(format!("p{period}-{}", &codec::hex(&codec::sha256(&[raw]))[..16]))
    }

    /// The job PDA's state for the update saved in `dir`, if one is saved.
    fn job_on_chain(&self, raw: &[u8], dir: &Path) -> Result<Option<Job>, Fail> {
        let Ok(update) = std::fs::read(dir.join("update.ssz")) else { return Ok(None) };
        let id = codec::job_id(raw, &codec::sha256(&[&update]));
        let state = self.chain.state(&codec::job_address(&self.ids.program, &id), &self.ids.program)?;
        Ok(Some(job_state(state.as_deref(), raw)))
    }

    /// The job id of the update saved in `dir` on the store `raw` (`prev.bin` when `raw` is None).
    fn job_id_of(&self, dir: &Path, raw: Option<&[u8]>) -> Option<[u8; 32]> {
        let update = std::fs::read(dir.join("update.ssz")).ok()?;
        let prev = match raw {
            Some(r) => r.to_vec(),
            None => std::fs::read(dir.join("prev.bin")).ok()?,
        };
        Some(codec::job_id(&prev, &codec::sha256(&[&update])))
    }

    fn open_jobs_file(&self) -> PathBuf {
        self.jobs_dir.join("open-jobs")
    }

    /// The job ids waiting to be closed (`<jobs>/open-jobs`, one `0x…` per line).
    pub fn open_jobs(&self) -> Vec<[u8; 32]> {
        std::fs::read_to_string(self.open_jobs_file()).unwrap_or_default().lines().filter_map(|l| codec::word(l.trim()).ok()).collect()
    }

    fn write_open_jobs(&self, ids: &[[u8; 32]]) {
        let f = self.open_jobs_file();
        if ids.is_empty() {
            let _ = std::fs::remove_file(f);
            return;
        }
        let _ = std::fs::create_dir_all(&self.jobs_dir);
        let text: String = ids.iter().map(|i| format!("0x{}\n", codec::hex(i))).collect();
        let tmp = f.with_extension("tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, f);
        }
    }

    /// Queue a job for closing (lc-handoff.sh `job_done`).
    fn queue_close(&mut self, id: [u8; 32]) {
        let mut ids = self.open_jobs();
        if !ids.contains(&id) {
            ids.push(id);
            self.write_open_jobs(&ids);
        }
    }

    /// A job directory this follower is done with: its job is queued for closing when this follower
    /// opened it (`begun`) or finished it, then the directory goes.
    fn retire_dir(&mut self, dir: &Path, raw: Option<&[u8]>, ours: bool) {
        if ours || dir.join("begun").exists() {
            if let Some(id) = self.job_id_of(dir, raw) {
                self.queue_close(id);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// lc-handoff.sh `close_jobs`, with the chain read first so no CLI runs for a job that cannot
    /// close yet: a Done job, or an open one whose store has moved, is closed; a job the chain no
    /// longer holds is dropped; an open job on the current store waits. Job directories of an
    /// earlier store are retired into the queue first. A failed close is kept and tried again
    /// `CLOSE_RETRY_MS` later; nothing here stops the follower or counts as a failure.
    fn close_jobs(&mut self, raw: &[u8]) {
        if let Ok(rd) = std::fs::read_dir(&self.jobs_dir) {
            let current = codec::hex(&codec::sha256(&[raw]))[..16].to_owned();
            let stale: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with('p') && !n.ends_with(&current))).collect();
            for d in stale {
                self.retire_dir(&d, None, false);
            }
        }
        let ids = self.open_jobs();
        if ids.is_empty() {
            return;
        }
        let now = self.clock.now_ms();
        let mut keep = Vec::new();
        for id in ids {
            let hex = format!("0x{}", codec::hex(&id));
            if self.close_retry.get(&id).is_some_and(|t| now < *t) {
                keep.push(id);
                continue;
            }
            let state = match self.chain.state(&codec::job_address(&self.ids.program, &id), &self.ids.program) {
                Ok(s) => s,
                Err(f) => {
                    self.log.event("warn", "close", &[("job", hex.as_str().into()), ("why", f.what.as_str().into())]);
                    keep.push(id);
                    continue;
                }
            };
            match job_state(state.as_deref(), raw) {
                Job::Absent => {
                    self.log.event("info", "closed", &[("job", hex.as_str().into()), ("why", "already closed".into())]);
                    self.close_retry.remove(&id);
                    continue;
                }
                Job::OpenOnStore => {
                    keep.push(id); // closes once the store has moved (the program refuses before)
                    continue;
                }
                Job::Done | Job::OpenStale => {}
            }
            match self.submit.close_job(&id) {
                Ok(Sent::Applied { tx, block, fee }) => {
                    self.status.count("closed");
                    self.close_retry.remove(&id);
                    self.log.event("info", "closed", &[("job", hex.as_str().into()), ("tx", tx.unwrap_or_default().into()), ("block", block.map_or(serde_json::Value::Null, Into::into)), ("fee", fee.map_or(serde_json::Value::Null, |f| f.to_string().into()))]);
                }
                Ok(Sent::Refused { why, .. }) if why.starts_with("no job") => {
                    self.close_retry.remove(&id);
                    self.log.event("info", "closed", &[("job", hex.as_str().into()), ("why", "already closed".into())]);
                }
                other => {
                    let why = match other {
                        Ok(s) => format!("{s:?}"),
                        Err(f) => f.what,
                    };
                    self.log.event("warn", "close", &[("job", hex.as_str().into()), ("why", format!("not closed ({why}); next time").into())]);
                    self.close_retry.insert(id, now + CLOSE_RETRY_MS);
                    keep.push(id);
                }
            }
        }
        self.write_open_jobs(&keep);
        self.status.set_open_jobs(keep.len());
    }

    /// lc-handoff.sh `public_capped`: a public Finish over the cycle cap and no private path. The
    /// job is queued for closing, its directory goes, and no new Begin for this period goes out
    /// until Ethereum's best update has more signers than this one.
    fn public_capped(&mut self, raw: &[u8], dir: &Path, period: u64, signers: Option<u16>, why: &str) -> Next {
        let n = signers.unwrap_or(self.policy.min_signers);
        let _ = std::fs::write(self.capped_file(period), format!("{n}\n"));
        self.retire_dir(dir, Some(raw), true);
        self.signers.remove(&period);
        self.status.count("over_cap");
        let msg = format!(
            "period {period}: Finish over the cycle cap ({}/512 signers) and no private path; its job is queued for closing and no new Begin goes out until Ethereum's best update has more signers",
            signers.map_or("?".into(), |s| s.to_string())
        );
        self.log.event("warn", "over_cap", &[("step", "period finish".into()), ("period", period.into()), ("signers", n.into()), ("why", why.into()), ("detail", msg.as_str().into())]);
        self.status.set_state("following", Some(&msg));
        self.close_jobs(raw);
        Next::At(self.clock.now_ms() + QUIET_MS)
    }

    fn period(&mut self, raw: &[u8], _store: &Store, period: u64) -> Result<Next, Fail> {
        let dir = self.job_dir(raw, period);
        // R5: a job begun before (by us, before a restart, or by another operator with the same
        // update) is finished, never begun again.
        let mut job = self.job_on_chain(raw, &dir)?;
        if job != Some(Job::OpenOnStore) {
            if !self.still_needed(raw, "period begin")? {
                return Ok(Next::At(self.clock.now_ms() + QUIET_MS));
            }
            std::fs::create_dir_all(&dir).map_err(|e| Fail::new(format!("{}: {e}", dir.display())))?;
            std::fs::write(dir.join("prev.bin"), raw).map_err(|e| Fail::new(format!("{}: {e}", dir.display())))?;
            self.status.set_state("submitting", Some(&format!("period {period} update, Begin")));
            let sent = self.submit.period_begin(&dir)?;
            job = self.job_on_chain(raw, &dir)?;
            let dropped = self.job_id_of(&dir, Some(raw)).is_some_and(|id| self.open_jobs().contains(&id));
            match (&sent, job) {
                (Sent::Applied { .. }, _) => {
                    let _ = std::fs::write(dir.join("begun"), b"");
                    self.after_send("period begin", raw, sent)?;
                }
                (Sent::Refused { .. } | Sent::Reverted { .. }, Some(Job::OpenOnStore)) if dropped => {
                    // The update the CLI fetched is the one whose job this follower gave up on (over
                    // the cap, or its Finish refused twice): wait for another, never finish it.
                    let _ = std::fs::remove_dir_all(&dir);
                    let why = format!("period {period}: the best update is still the one whose job was dropped; waiting for another");
                    self.status.set_state("following", Some(&why));
                    self.log.event("info", "skip", &[("step", "period begin".into()), ("why", why.as_str().into())]);
                    return Ok(Next::At(self.clock.now_ms() + self.poll_s * 1000));
                }
                (Sent::Refused { .. }, Some(Job::OpenOnStore)) => {
                    // The same job is already open (another operator's Begin). Its opener normally
                    // finishes it within seconds: wait the quiet period instead of racing its Finish
                    // (a lost Finish race reverts and costs a fee, seen on a local chain 2026-11-19);
                    // the next cycle finishes it only if it is still open (R5, R9).
                    self.status.count("skipped_other");
                    self.log.event("info", "skip", &[("step", "period begin".into()), ("why", "this job is already open on chain: finishing it after a quiet wait unless its opener does (R5, R9)".into())]);
                    return Ok(Next::At(self.clock.now_ms() + QUIET_MS));
                }
                (Sent::Reverted { tx, block }, Some(Job::OpenOnStore | Job::Done)) => {
                    // Lost the Begin race: another operator's identical Begin landed first (the job id
                    // has no operator in it), so ours reverted. Not a reason to stop: the job is open
                    // (or already done). Look again after a quiet wait rather than racing the winner's
                    // Finish too; the next cycle finishes the job only if it is still open (R9).
                    self.status.count("reverted");
                    self.log.event("warn", "reverted", &[("step", "period begin".into()), ("tx", tx.clone().unwrap_or_default().into()), ("block", block.map_or(serde_json::Value::Null, Into::into)), ("why", "lost the Begin race; this job is open on chain".into())]);
                    self.status.set_state("following", Some("lost a Begin race to another operator; the job is open on chain"));
                    return Ok(Next::At(self.clock.now_ms() + QUIET_MS));
                }
                _ => return self.after_send("period begin", raw, sent),
            }
            if job != Some(Job::OpenOnStore) {
                return Err(Fail::new("period Begin reported applied, but no open job is found on chain for the saved update"));
            }
        }
        if !self.still_needed(raw, "period finish")? {
            self.retire_dir(&dir, Some(raw), false);
            return Ok(Next::At(self.clock.now_ms() + QUIET_MS));
        }
        self.status.set_state("submitting", Some(&format!("period {period} update, Finish")));
        let sent = self.submit.period_finish(&dir)?;
        match sent {
            Sent::Applied { .. } => {
                let next = self.after_send("period finish", raw, sent);
                // lc-handoff.sh `job_done`: the job is Done now; close it at once.
                self.retire_dir(&dir, Some(raw), true);
                let _ = std::fs::remove_file(self.capped_file(period));
                if let Ok((after, _)) = self.read_store() {
                    self.close_jobs(&after);
                }
                next
            }
            Sent::OverCap { signers, why } => Ok(self.public_capped(raw, &dir, period, signers, &why)),
            Sent::Refused { ref code, ref why } if !matches!(code.as_deref(), Some("RFP021-E09" | "RFP021-E10")) && !why.starts_with("not newer") => {
                // lc-handoff.sh: a Finish refused for another reason is retried next time; a pending
                // Finish refused again is dropped (its job queued for closing).
                let tries = std::fs::read_to_string(dir.join("finish-refused")).ok().and_then(|t| t.trim().parse::<u32>().ok()).unwrap_or(0) + 1;
                if tries >= 2 {
                    let msg = format!("period {period}: the Finish of the pending job was refused again ({}{why}); dropped", code.clone().map(|c| c + " ").unwrap_or_default());
                    self.retire_dir(&dir, Some(raw), true);
                    self.status.count("refused");
                    self.log.event("warn", "dropped", &[("step", "period finish".into()), ("why", msg.as_str().into())]);
                    self.status.set_state("following", Some(&msg));
                    return Ok(Next::At(self.clock.now_ms() + QUIET_MS));
                }
                let _ = std::fs::write(dir.join("finish-refused"), tries.to_string());
                self.after_send("period finish", raw, sent)
            }
            other => self.after_send("period finish", raw, other),
        }
    }
}
