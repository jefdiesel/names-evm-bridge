// SPDX-License-Identifier: MIT OR Apache-2.0
//! Remove on the Names app's card (`receive_remove`, `send_back_remove`): a stale receive or
//! send-back leaves the list only when removing it can't lose money, and the module checks that
//! itself, at the call, on the row's own deployment. Never from an earlier status, never from what
//! the app says. The module runs `concurrency: single`, so nothing moves between the check and the
//! removal. Every answer is a success: `{removed, id, code, text, checked}`.
//!
//! A receive is removed when its commitment has no deposit in its vault at the latest block (the
//! count, the complete logs and `commitmentUsed` read at that one block), or when its claim
//! nullifier is spent on its bridge (a fresh read). A send-back is removed when its release
//! nullifier is spent on its vault, or when nothing was sent, nothing is with the Names Wallet and
//! the LEZ blocks up to the tip carry no burn of its exit.
//!
//! Removal keeps a tombstone (the row, public data only, with `removed_at` and `removed_code`) in
//! `positions.json` (`removed_deposits`, `removed_send_backs`): key and exit indexes are never
//! handed out again, a late deposit to a code removed as `no_deposit` brings its receive back
//! (`restore_removed_receives`, from every read of that vault's deposits; a receive removed as
//! `claimed` stays removed), and a removed exit can be followed again.
//! Neither call asks the Names Wallet for a secret.

use crate::config::Deployment;
use crate::eth::{self, Words};
use crate::lez;
use crate::receive::ReceiveEvents;
use crate::util::{self, hex0x, hex32, now_ms};
use crate::wallet::{self, Fail};
use crate::Bridge;
use serde_json::{json, Value};

/// LEZ blocks read at most in one `send_back_remove` (30 range reads); past that the call reads
/// this many, keeps how far it got and asks to be pressed again.
pub const SCAN_MAX: u64 = 3000;

/// Said of an entry on a bridge whose LEZ network was shut down.
fn gone(d: &Deployment) -> String {
    format!("This is on {}, which is closed: {} It can't be checked any more, so it stays.", crate::config::plain_label(&d.name), d.closed)
}

fn answer(id: &str, removed: bool, code: &str, text: impl Into<String>, checked: Value) -> Value {
    json!({ "removed": removed, "id": id, "code": code, "text": text.into(), "checked": checked })
}

fn bump(checked: &mut Value, chain: &str, n: u64) {
    checked["reads"][chain] = json!(checked["reads"][chain].as_u64().unwrap_or(0) + n);
}

/// Words for a Names Wallet that gave no usable answer (busy, silent, gone, or refusing the ask).
fn wallet_why(f: &Fail) -> String {
    match f {
        Fail::Busy => "your Names Wallet is busy with another call".to_owned(),
        Fail::NoAnswer => "your Names Wallet didn't answer in time".to_owned(),
        Fail::Unreachable => "your Names Wallet isn't reachable (is the Names app open?)".to_owned(),
        Fail::Refused { error, .. } => format!("your Names Wallet couldn't say ({error})"),
    }
}

/// What a request of the Names Wallet for a burn says now.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Asked {
    /// Waiting for the person, or being proved or sent: the burn may still go out.
    Running,
    /// The wallet signed it, sent it, or got as far as sending it: a burn may exist.
    Sent,
    /// Rejected, lapsed, cancelled or failed before anything was sent.
    Ended,
}

impl Asked {
    fn word(self) -> &'static str {
        match self {
            Asked::Running => "running",
            Asked::Sent => "sent",
            Asked::Ended => "ended",
        }
    }
}

impl Bridge {
    // ── Receives ─────────────────────────────────────────────────────────

    /// `receive_remove(id)`.
    pub(crate) fn receive_remove_now(&mut self, id: &str) -> Result<Value, String> {
        let id = id.trim();
        let Some(row) = self.store().find_deposit(id)? else {
            return Ok(answer(id, false, "not_found", "It was already gone from this computer.", Value::Null));
        };
        let mut checked = json!({ "deployment": row["deployment"], "vault": null, "commitment": row["commitment"], "deposit_found": null, "claimed": null,
                                  "block": null, "reads": { "sepolia": 0, "lez": 0 } });
        // Only a receive whose secret the Names Wallet makes: a row that holds a secret of its own (an
        // imported deposit, a CLI-mode one) is that secret's only copy on this computer.
        if row.get("secret").is_some() || row["derivation"] != "names-app" {
            return Ok(answer(id, false, "unknown", "This deposit's secret is kept only on this computer (your Names Wallet didn't make it), so it is never removed here.", checked));
        }
        // Read on the deployment it was made on; none kept (an older build): nothing can be checked.
        let d = match self.deposit_deployment(&row) {
            Ok(d) => d,
            Err(why) => return Ok(answer(id, false, "unknown", why, checked)),
        };
        checked["deployment"] = json!(d.name);
        checked["vault"] = json!(util::checksum_address(&d.vault));
        let Some(c) = row["commitment"].as_str().and_then(|c| hex32(c).ok()) else {
            return Ok(answer(id, false, "unknown", "This receive kept no commitment, so it can't be checked; it stays.", checked));
        };
        let found = match self.deposit_found_now(&d, &c, &mut checked) {
            Ok(f) => f,
            Err(e) => {
                return Ok(answer(id, false, "unreachable", format!("Couldn't read Sepolia just now ({e}), so nothing was removed. Try again in a moment."), checked));
            }
        };
        checked["deposit_found"] = json!(found);
        if !found {
            self.tombstone_receive(&row, "no_deposit")?;
            return Ok(answer(id, true, "no_deposit", "No deposit was made for this code. Removed.", checked));
        }
        // Deposited: removed only once its claim nullifier is spent on its own bridge, read now.
        match self.receive_claimed_now(&row, &d, &mut checked) {
            Ok(Some(true)) => {
                checked["claimed"] = json!(true);
                self.tombstone_receive(&row, "claimed")?;
                Ok(answer(id, true, "claimed", "Already claimed. Removed from the list.", checked))
            }
            Ok(Some(false)) => {
                checked["claimed"] = json!(false);
                Ok(answer(id, false, "deposited", "A deposit was made for this code and isn't claimed yet, so it stays.", checked))
            }
            Ok(None) if !d.closed.is_empty() => Ok(answer(id, false, "unknown", format!("A deposit was made for this code. {}", gone(&d)), checked)),
            Ok(None) => Ok(answer(id, false, "deposited", "A deposit was made for this code, and this computer hasn't seen it claimed, so it stays.", checked)),
            Err(e) => Ok(answer(id, false, "unreachable", format!("Couldn't read {} just now ({e}), so nothing was removed. Try again in a moment.", d.network), checked)),
        }
    }

    /// Whether the vault of `d` holds a deposit for commitment `c`, read now: its whole deposit list
    /// (`receive_events`: exactly its `depositCount()` events, up to Sepolia's latest block), then
    /// `commitmentUsed(c)`. Either sign counts as deposited. A list not read to the end is a wait.
    fn deposit_found_now(&mut self, d: &Deployment, c: &[u8; 32], checked: &mut Value) -> Result<bool, String> {
        let events = match self.receive_events(d).map_err(|e| e.message)? {
            ReceiveEvents::Done { events, latest, calls, .. } => {
                checked["block"] = json!(latest);
                bump(checked, "sepolia", u64::from(calls));
                events
            }
            ReceiveEvents::Reading { progress, .. } => return Err(progress.message()),
        };
        let used = Words(&self.eth_for(d.chain_id)?.call(&d.vault, &eth::calldata("commitmentUsed(bytes32)", &[*c]))?).boolean(0)?;
        bump(checked, "sepolia", 1);
        Ok(used || events.iter().any(|e| e.commitment == *c))
    }

    /// Whether receive `row` was claimed on the bridge of `d`. A public deposit's claim number is read
    /// on LEZ now. A private one's is never sent to a server before its claim, so it is looked for in
    /// this computer's own record and the blocks kept here. None: it can't be told.
    fn receive_claimed_now(&self, row: &Value, d: &Deployment, checked: &mut Value) -> Result<Option<bool>, String> {
        if row["account_kind"] != "public" {
            let seen = (row["claimed"] == true && self.local_claim_confirmed(row)) || self.claimed_in_kept_blocks(row, d).is_some();
            return Ok(seen.then_some(true));
        }
        if row["claimed"] == true && self.local_claim_confirmed(row) {
            return Ok(Some(true));
        }
        if !d.closed.is_empty() {
            return Ok(None);
        }
        let rpc = self.lez_rpc_for(d).map_err(|r| r.message)?;
        let bridge = util::lez_account(&d.bridge_program)?;
        bump(checked, "lez", 1);
        let cfg = lez::bridge_config(rpc.as_ref(), &bridge)?.ok_or_else(|| format!("there is no bridge on {} (the network may have been reset)", d.network))?;
        let Some(nf) = Self::deposit_nullifier(row, cfg.pre_fix()) else { return Ok(None) };
        bump(checked, "lez", 1);
        Ok(Some(lez::bridge_pda_used(rpc.as_ref(), &bridge, &lez::nullifier_seed(&nf)).map_err(|p| crate::retry::plain_lez_problem(&p))?))
    }

    /// Moves receive `row` to the tombstones (`removed_deposits`) in one save.
    fn tombstone_receive(&self, row: &Value, code: &str) -> Result<(), String> {
        let s = self.store();
        let mut all = s.load()?;
        let id = row["id"].clone();
        all["deposits"].as_array_mut().unwrap().retain(|x| x["id"] != id);
        let mut t = row.clone();
        t["token"] = row["eth_token"].clone();
        t["removed_at"] = json!(now_ms() / 1000);
        t["removed_code"] = json!(code);
        if !all["removed_deposits"].is_array() {
            all["removed_deposits"] = json!([]);
        }
        let list = all["removed_deposits"].as_array_mut().unwrap();
        list.retain(|x| x["id"] != id);
        list.push(t);
        s.save(&all)
    }

    /// Receives removed as `no_deposit` on deployment `d` whose commitment is now in its vault
    /// (someone deposited with an old code): back in the list, as they were before the removal.
    /// `events` are that vault's deposits as just read. A receive removed as `claimed` stays
    /// removed (its commitment is in the vault for good). The ids brought back.
    pub(crate) fn restore_removed_receives(&self, d: &Deployment, events: &[eth::DepositEvent]) -> Result<Vec<String>, String> {
        let s = self.store();
        let mut all = s.load()?;
        let list = all["removed_deposits"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            return Ok(Vec::new());
        }
        let (back, keep): (Vec<Value>, Vec<Value>) = list.into_iter().partition(|t| {
            t["removed_code"] == "no_deposit" && t["deployment"] == d.name.as_str() && t["commitment"].as_str().and_then(|c| hex32(c).ok()).is_some_and(|c| events.iter().any(|e| e.commitment == c))
        });
        if back.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for mut t in back {
            if let Some(o) = t.as_object_mut() {
                // Its wait starts again from when it is seen claimable.
                for k in ["token", "removed_at", "removed_code", "receive", "claim_after", "claim_delay_s", "claim_anchored_at"] {
                    o.remove(k);
                }
                o.insert("restored_at".into(), json!(now_ms() / 1000));
            }
            let deposits = all["deposits"].as_array_mut().unwrap();
            deposits.retain(|x| x["id"] != t["id"]);
            ids.push(t["id"].as_str().unwrap_or_default().to_owned());
            deposits.push(t);
        }
        all["removed_deposits"] = json!(keep);
        s.save(&all)?;
        Ok(ids)
    }

    /// After a read of `d`'s deposits that this module cached (`receive_status`): the removed
    /// receives it shows deposited come back. Nothing is read.
    pub(crate) fn restore_from_cached_events(&self, d: &Deployment) {
        let vault = hex0x(&d.vault);
        if let Some((v, _, events)) = self.relayed.log_cache.as_ref() {
            if *v == vault {
                let _ = self.restore_removed_receives(d, events);
            }
        }
    }

    // ── Send-backs ───────────────────────────────────────────────────────

    /// `send_back_remove(id)`.
    pub(crate) fn send_back_remove_now(&mut self, id: &str) -> Result<Value, String> {
        let id = id.trim();
        let Some(mut r) = self.sb_all()?.into_iter().find(|s| s["id"] == id) else {
            return Ok(answer(id, false, "not_found", "It was already gone from this computer.", Value::Null));
        };
        let mut checked = json!({ "deployment": r["deployment"], "exit_commitment": r["exit_commitment"], "burn_found": null, "wallet_job_state": null,
                                  "released": null, "lez_tip": null, "reads": { "sepolia": 0, "lez": 0 } });
        // Its own deployment, never the current one by default (a record from before deployments
        // were kept names none: it can't be checked).
        let name = r["deployment"].as_str().unwrap_or_default().to_owned();
        let Some(d) = (!name.is_empty()).then(|| self.deployment_named(&name)).flatten() else {
            return Ok(answer(id, false, "unknown", "This send-back doesn't name a bridge this app lists, so it can't be checked; it stays.", checked));
        };
        let (Some(e), Some(nf)) = (r["exit_commitment"].as_str().and_then(|x| hex32(x).ok()), r["release_nullifier"].as_str().and_then(|x| hex32(x).ok())) else {
            return Ok(answer(id, false, "unknown", "This send-back kept no exit commitment, so it can't be checked; it stays.", checked));
        };

        // 1. Released on Ethereum: its own vault, read now, at any stage.
        bump(&mut checked, "sepolia", 1);
        let released = self.eth_for(d.chain_id).and_then(|eth| Words(&eth.call(&d.vault, &eth::calldata("releaseNullifierSpent(bytes32)", &[nf]))?).boolean(0));
        match &released {
            Ok(true) => {
                checked["released"] = json!(true);
                self.tombstone_send_back(&r, "released")?;
                return Ok(answer(id, true, "released", "Already released on Ethereum. Removed from the list.", checked));
            }
            Ok(false) => checked["released"] = json!(false),
            Err(_) => {}
        }

        // 2. Anything sent, found or under way locally: in flight.
        let stage = r["stage"].as_str().unwrap_or("planned").to_owned();
        let sent = r["burn_tx"].is_string()
            || r["burn_block"].as_u64().is_some()
            || r["settle_id"].is_string()
            || r["relay_attempt"].as_u64().is_some()
            || r["burn_may_have_posted"] == true
            || r["burn_had_ambiguous"] == true
            || r["prove_job"].is_string()
            || r["root"].is_string()
            || !matches!(stage.as_str(), "planned" | "approve");
        if sent {
            if let Err(err) = released {
                return Ok(answer(id, false, "unreachable", format!("A burn for this send-back was sent, and Sepolia couldn't be read just now to see whether it was released ({err}); nothing was removed. Try again in a moment."), checked));
            }
            checked["burn_found"] = json!(r["burn_block"].as_u64().is_some() || r["burn_tx"].is_string());
            return Ok(answer(id, false, "in_flight", "A burn for this send-back was already sent, so it stays.", checked));
        }

        // 3. Nothing with the Names Wallet. A proposal that got no answer may still be in the Names app
        //    (a private burn approved there is proved and sent by the wallet itself, possibly much
        //    later): never removed, however old.
        if r["request"] == "unanswered" {
            checked["wallet_job_state"] = json!("unanswered");
            return Ok(answer(id, false, "with_wallet", "A proposal of this burn got no answer, so it may still be waiting in your Names app. Reject it there if it is; this send-back stays.", checked));
        }
        let jobs: Vec<Value> = self.wstate()?["jobs"].as_array().cloned().unwrap_or_default().into_iter().filter(|j| j["kind"] == "send_back" && j["subject"] == id).collect();
        if r["wallet_job"].as_str().is_some_and(|w| !jobs.iter().any(|j| j["id"] == w)) {
            checked["wallet_job_state"] = json!("unknown");
            return Ok(answer(id, false, "with_wallet", "This send-back's request in your Names Wallet isn't recorded here any more, so whether it ended can't be told; it stays.", checked));
        }
        let mut asks: Vec<(String, Option<Value>)> = jobs.iter().filter_map(|j| j["request"].as_str().map(|q| (q.to_owned(), Some(j.clone())))).collect();
        if let Some(q) = r["request"].as_str() {
            if !asks.iter().any(|(x, _)| x == q) {
                asks.push((q.to_owned(), None));
            }
        }
        let mut states = Vec::new();
        for (q, rec) in &asks {
            match self.burn_request_now(q, rec.as_ref()) {
                Ok(s) => states.push(s),
                Err(why) => {
                    checked["wallet_job_state"] = json!("unasked");
                    return Ok(answer(id, false, "unreachable", format!("Couldn't ask how this burn's request stands: {why}. Nothing was removed; try again in a moment."), checked));
                }
            }
        }
        let summary = [Asked::Sent, Asked::Running, Asked::Ended].into_iter().find(|s| states.contains(s));
        checked["wallet_job_state"] = json!(summary.map_or("none", Asked::word));
        match summary {
            Some(Asked::Sent) => return Ok(answer(id, false, "in_flight", "Your Names Wallet signed or sent this burn, so it stays.", checked)),
            Some(Asked::Running) => {
                return Ok(answer(id, false, "with_wallet", "The burn is waiting in your wallet. Reject it there first; this send-back stays.", checked));
            }
            _ => {}
        }

        if !d.closed.is_empty() {
            return Ok(answer(id, false, "unknown", gone(&d), checked));
        }

        // 4. Nothing on LEZ: every block not read yet for this exit, up to the tip, read now (earlier
        //    blocks since the plan were read by the status polls and the burn's own checks, which keep
        //    `scanned_to` only past blocks read in full).
        let rpc = match self.lez_rpc_for(&d) {
            Ok(x) => x,
            Err(p) => return Ok(answer(id, false, "unreachable", format!("{} can't be read now ({}); nothing was removed.", d.network, p.message), checked)),
        };
        bump(&mut checked, "lez", 1);
        let tip = match rpc.call("getLastBlockId", json!([])).and_then(|v| lez::parse_tip_height(&v)) {
            Ok(t) => t,
            Err(p) => return Ok(answer(id, false, "unreachable", format!("Couldn't read {} just now ({}), so nothing was removed. Try again in a moment.", d.network, crate::retry::plain_lez_problem(&p)), checked)),
        };
        checked["lez_tip"] = json!(tip);
        let Some(done) = r["scanned_to"].as_u64() else {
            return Ok(answer(id, false, "unknown", "This send-back kept no record of the blocks read for it, so it can't be checked; it stays.", checked));
        };
        if tip < done {
            return Ok(answer(
                id,
                false,
                "unreachable",
                format!("{} answers block {tip}, below block {done} this send-back was read up to: the network was reset or the endpoint is behind. Nothing was removed.", d.network),
                checked,
            ));
        }
        let to = tip.min(done.saturating_add(SCAN_MAX));
        let (found, last, problem) = if to > done {
            let raw = match self.lez_raw_rpc_for(&d) {
                Ok(x) => x,
                Err(p) => return Ok(answer(id, false, "unreachable", format!("{} can't be read now ({}); nothing was removed.", d.network, p.message), checked)),
            };
            let scan = lez::scan_blocks(raw.as_ref(), &self.data, &e, done + 1, to, Self::sb_scan_range(&r));
            bump(&mut checked, "lez", u64::from(scan.reads));
            Self::sb_update_scan_range(&mut r, &scan, true);
            (scan.found, scan.last, scan.problem)
        } else {
            (None, done, None)
        };
        r["scanned_to"] = json!(last.max(done));
        if let Some(b) = found {
            // In a block; whether it applied is read by the next status.
            Self::mark_burn_included(&mut r, b);
            self.sb_put(&r)?;
            checked["burn_found"] = json!(true);
            return Ok(answer(id, false, "in_flight", format!("A burn of this exit is in block {b} of {} (sent from another install, or by your wallet), so it stays.", d.network), checked));
        }
        checked["burn_found"] = json!(false);
        if let Some(p) = problem {
            self.sb_put(&r)?;
            return Ok(answer(id, false, "unreachable", format!("Couldn't read {} past block {} ({}), so nothing was removed. Try again in a moment.", d.network, last.max(done), crate::retry::plain_lez_problem(&p)), checked));
        }
        if to < tip {
            self.sb_put(&r)?;
            return Ok(answer(id, false, "unreachable", format!("Read {} up to block {to} of {tip} for this send-back; press Remove again to read the rest. Nothing was removed yet.", d.network), checked));
        }
        self.tombstone_send_back(&r, "never_burned")?;
        Ok(answer(id, true, "never_burned", "Nothing was burned for this send-back. Removed.", checked))
    }

    /// Where a burn's request in the Names Wallet stands: a job record that ended says so; one that
    /// runs (or none) is asked once now (`request_status`). Err: the wallet gave no usable answer.
    fn burn_request_now(&self, request: &str, rec: Option<&Value>) -> Result<Asked, String> {
        let reached = |s: &Value| matches!(s["phase"].as_str(), Some("submit" | "confirm")) || s["tx"].is_string();
        if let Some(j) = rec {
            let went = reached(&j["last_status"]);
            match j["state"].as_str() {
                Some("done") => return Ok(Asked::Sent),
                Some("cancelled" | "failed") => return Ok(if went { Asked::Sent } else { Asked::Ended }),
                _ => {}
            }
        }
        let s = wallet::names_once("request_status", json!([request])).map_err(|f| wallet_why(&f))?;
        let went = reached(&s) || rec.is_some_and(|j| reached(&j["last_status"]));
        let state = match rec {
            Some(j) => wallet::job_view(j, Some(&s), now_ms())["state"].as_str().unwrap_or("running").to_owned(),
            None => s["state"].as_str().unwrap_or("pending").to_owned(),
        };
        Ok(match state.as_str() {
            "done" => Asked::Sent,
            "failed" | "cancelled" | "rejected" | "expired" => {
                if went {
                    Asked::Sent
                } else {
                    Asked::Ended
                }
            }
            _ => Asked::Running,
        })
    }

    /// Moves send-back `r` to the tombstones (`removed_send_backs`) in one save. The exit counter
    /// (`wallet.json` `exit_next`) is left as it is: a later plan never makes the same exit.
    fn tombstone_send_back(&self, r: &Value, code: &str) -> Result<(), String> {
        let s = self.store();
        let mut all = s.load()?;
        let id = r["id"].clone();
        if let Some(l) = all["send_backs"].as_array_mut() {
            l.retain(|x| x["id"] != id);
        }
        let mut t = r.clone();
        t["token"] = r["eth_token"].clone();
        t["nf_r"] = r["release_nullifier"].clone();
        t["removed_at"] = json!(now_ms() / 1000);
        t["removed_code"] = json!(code);
        if !all["removed_send_backs"].is_array() {
            all["removed_send_backs"] = json!([]);
        }
        let list = all["removed_send_backs"].as_array_mut().unwrap();
        list.retain(|x| x["id"] != id);
        list.push(t);
        s.save(&all)
    }
}
