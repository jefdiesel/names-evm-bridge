// SPDX-License-Identifier: MIT OR Apache-2.0
//! "Receive from Ethereum" (modules/NAMES-RECEIVE.md): where a deposit the wallet made the
//! secret for stands, cheaply enough for a 60 s poll, and its claim checked without a file.
//!
//! `receive_status(id)` reads, per call:
//! - Sepolia: `latest`, `finalized` and the vault's `depositCount()` (3 calls). The vault's
//!   `Deposit` logs are read again only when the count changed since the last call (cached in
//!   memory).
//! - LEZ: once per session the bridge's Config (its nullifier formula). Then, for a final deposit,
//!   the recorded-root accounts of the newest final roots that include its leaf, newest first, up
//!   to 8 (usually 1), and the deposit's nullifier account (1).
//!
//! Every deposit is read on the deployment it was made on (kept with it: `deployment`, `vault`,
//! `chain_id`), not on the current one: after v4 became the default, a deposit made on v3 is still
//! read in v3's vault and on v3's bridge. A deposit with none kept (an older build) is not guessed.
//!
//! Claimability is the relayed check's test (a root the bridge recorded on LEZ), not the RFP-021
//! attestation anchor that `deposits()` shows. No wallet call: "claimed" comes from the
//! nullifiers kept with the deposit when it was made or recovered.

use crate::eth::{self, DepositEvent};
use crate::lez;
use crate::util::{self, format_amount, hex0x, hex32, now_ms};
use crate::Bridge;
use serde_json::{json, Value};

/// Final roots tried, newest first, for a recorded one (as the relayed check).
const ROOT_TRIES: usize = 8;

pub(crate) enum ReceiveEvents {
    Done { events: Vec<DepositEvent>, latest: u64, finalized: u64, calls: u32 },
    Reading { progress: eth::ScanProgress, calls: u32 },
}

enum ReceiveErr {
    EthOutage,
    LezOutage(Option<u64>),
    Other(String),
}

/// Computes the live display `(stage, text)` for a stored receive status given the deposit's
/// persisted `claim_after` and `claim_early` override. Keeps `positions.json` free of dynamic
/// "(in X)" countdown strings so `receives()` always shows fresh timing and matches the gate.
fn apply_receive_delay(stage: &str, base_text: &str, claim_after: Option<u64>, override_recorded: bool, now_s: u64) -> (String, String) {
    if stage == "claimable" && !override_recorded {
        if let Some(ready_at) = claim_after {
            if now_s < ready_at {
                let when = crate::delay::format_utc_time(ready_at);
                let rem = util::duration_text(ready_at.saturating_sub(now_s));
                let text = format!(
                    "Waiting (privacy), ready at {when} (in {rem}). {}",
                    crate::delay::CLAIM_DELAY_WHY
                );
                return ("waiting".to_owned(), text);
            }
        }
    }
    (stage.to_owned(), base_text.to_owned())
}

impl Bridge {
    /// The vault's deposit events, read through the shared cached/budgeted reader (with an
    /// in-memory fast path when `depositCount()` hasn't moved and every cached event is finalized).
    pub(crate) fn receive_events(&mut self, d: &crate::config::Deployment) -> Result<ReceiveEvents, eth::VaultReadError> {
        let vault = hex0x(&d.vault);
        let cached = self.relayed.log_cache.clone().filter(|(v, _, _)| *v == vault);
        let budget = self.log_budget();
        let mut reader = std::mem::take(&mut self.relayed.log_reader);
        let outcome: Result<(ReceiveEvents, Option<(u64, Vec<DepositEvent>)>), eth::VaultReadError> = (|| {
            let eth = self.eth_for(d.chain_id).map_err(eth::VaultReadError::from_eth_err)?;
            let _scope = eth::read_scope(eth.as_ref());
            let finalized = eth.block("finalized").map_err(eth::VaultReadError::from_eth_err)?;
            let count = eth::Words(
                &eth.call(&d.vault, &eth::calldata("depositCount()", &[]))
                    .map_err(eth::VaultReadError::from_eth_err)?,
            )
            .u64(0)
            .map_err(eth::VaultReadError::from_eth_err)?;
            let latest = eth.block("latest").map_err(eth::VaultReadError::from_eth_err)?;
            match cached {
                Some((_, n, ev)) if n == count && ev.iter().all(|e| e.block <= finalized.number) => {
                    Ok((ReceiveEvents::Done { events: ev, latest: latest.number, finalized: finalized.number, calls: 3 }, None))
                }
                _ => {
                    let root_cfg = if !d.tokens.is_empty() && d.tokens.iter().all(|t| !t.denoms.is_empty()) {
                        util::hex32(&d.cfg_id).ok()
                    } else {
                        None
                    };
                    let denom_lookup = |token: &[u8; 20], idx: u32| -> Option<u128> {
                        d.tokens.iter().find(|t| &t.eth_token == token).and_then(|t| t.denoms.get(idx as usize).copied())
                    };
                    let root_check = root_cfg.map(|cfg_id| eth::VaultRootCheck { cfg_id, denoms: &denom_lookup });
                    match eth::read_vault_deposits_typed(
                        eth.as_ref(),
                        &self.data,
                        d.chain_id,
                        &d.vault,
                        d.vault_create_block,
                        finalized.number,
                        latest.number,
                        count,
                        budget,
                        &mut reader,
                        root_check.as_ref(),
                    )? {
                        eth::DepositRead::Done(ev) => Ok((ReceiveEvents::Done { events: ev.clone(), latest: latest.number, finalized: finalized.number, calls: 4 }, Some((count, ev)))),
                        eth::DepositRead::Reading(progress) => Ok((ReceiveEvents::Reading { progress, calls: 4 }, None)),
                    }
                }
            }
        })();
        self.relayed.log_reader = reader;
        let (res, update) = outcome?;
        if let Some((count, ev)) = update {
            self.relayed.log_cache = Some((vault, count, ev));
        }
        // A receive removed before anyone deposited with its code comes back once someone did (remove.rs).
        if let ReceiveEvents::Done { events, .. } = &res {
            self.restore_removed_receives(d, events).map_err(eth::VaultReadError::from_eth_err)?;
        }
        Ok(res)
    }

    /// Whether a local claim job of this install (CLI, Names Wallet, or relayed) confirmed that
    /// deposit `row` was claimed. A `claimed: true` flag written only from an RPC nullifier read
    /// can be cleared when a later honest nullifier read finds the PDA empty; a locally confirmed
    /// claim is kept.
    pub(crate) fn local_claim_confirmed(&self, row: &Value) -> bool {
        let id = row["id"].as_str().unwrap_or_default();
        if !id.is_empty()
            && self
                .runner()
                .list()
                .iter()
                .any(|j| j["subject"] == id && j["kind"] == "claim" && j["state"] == "done" && j["dry_run"] == false)
        {
            return true;
        }
        let Ok(wst) = self.wstate() else {
            // Fail closed: never clear a stored `claimed` flag if wallet.json cannot be read.
            return true;
        };
        if !id.is_empty()
            && wst["jobs"]
                .as_array()
                .is_some_and(|l| l.iter().any(|j| j["subject"] == id && j["kind"] == "claim" && j["state"] == "done"))
        {
            return true;
        }
        let nf = row["nullifier"].as_str();
        let nf_pre = row["nullifier_pre_fix"].as_str();
        wst["relayed_jobs"].as_array().is_some_and(|l| {
            l.iter().any(|j| {
                j["state"] == "done"
                    && j["meta"]["nullifier"].as_str().is_some_and(|jn| {
                        nf.is_some_and(|n| jn.eq_ignore_ascii_case(n))
                            || nf_pre.is_some_and(|n| jn.eq_ignore_ascii_case(n))
                    })
            })
        })
    }

    pub(crate) fn deposit_nullifier(row: &Value, pre_fix: bool) -> Option<[u8; 32]> {
        row[if pre_fix { "nullifier_pre_fix" } else { "nullifier" }]
            .as_str()
            .and_then(|x| hex32(x).ok())
            .or_else(|| {
                let k = row["secret"].as_str().and_then(|x| hex32(x).ok())?;
                if pre_fix {
                    Some(crate::relayed::claim_nullifier_pre_fix(&k))
                } else {
                    let acct = util::lez_account(row["account"].as_str()?.trim_start_matches("Private/").trim_start_matches("Public/")).ok()?;
                    let tok = util::eth_address(row["eth_token"].as_str()?).ok()?;
                    let denom = util::units(row["denom"].as_str()?).ok()?;
                    Some(crate::relayed::claim_nullifier(&k, &acct, &tok, denom))
                }
            })
    }

    /// Whether private deposit `row` was claimed, from the bridge's LEZ blocks this computer already
    /// keeps (`lez_blocks`: every block, not only ours), searched here: `Some(block)` when its claim
    /// number is in one. Never a question to a server, which could tie an unclaimed deposit to the
    /// claim that later uses the number. `None`: not seen (a hint, not proof); the claim itself asks
    /// once, just before it goes to the wallet.
    pub(crate) fn claimed_in_kept_blocks(&self, row: &Value, d: &crate::config::Deployment) -> Option<u64> {
        let bridge = util::lez_account(&d.bridge_program).ok()?;
        let config_pda = lez::pda(&bridge, &lez::CONFIG_SEED);
        let path = crate::lez_blocks::cache_path(&self.data, &d.name, &config_pda);
        if !path.exists() {
            return None;
        }
        let ids: Vec<[u8; 32]> = [false, true]
            .into_iter()
            .filter_map(|pre_fix| Self::deposit_nullifier(row, pre_fix))
            .map(|nf| lez::pda(&bridge, &lez::nullifier_seed(&nf)))
            .collect();
        let kept = crate::lez_blocks::BlockCache::load(&path, &d.name, config_pda, crate::lez_blocks::genesis_block(d));
        kept.find_commitments(&ids).into_values().max()
    }

    /// Re-reads the claim nullifier PDA on LEZ for a deposit and reconciles `row["claimed"]`:
    /// - When not yet marked claimed and the nullifier PDA is spent, marks `claimed: true` (and
    ///   clears any stale non-claimed `receive` cache).
    /// - When marked `claimed: true`, no local claim job of this install confirmed the claim, and
    ///   the nullifier PDA is empty, clears `claimed` (and any stale `receive.stage == "claimed"`).
    /// Returns `true` if `row` changed.
    pub(crate) fn recheck_claimed_nullifier(&mut self, row: &mut Value, d: &crate::config::Deployment) -> bool {
        let already_claimed = row["claimed"] == true;
        if already_claimed && self.local_claim_confirmed(row) {
            return false;
        }
        // A private deposit's claim number is never sent to a server before its claim: answered from
        // the blocks kept here. (A public claim publishes the deposit's secret anyway.)
        // One marked claimed with nothing here to show for it is asked about, so that a server's
        // false "already claimed" can't lock a deposit for good.
        if row["account_kind"] != "public" && (!already_claimed || self.claimed_in_kept_blocks(row, d).is_some()) {
            if already_claimed || self.claimed_in_kept_blocks(row, d).is_none() {
                return false;
            }
            row["claimed"] = json!(true);
            if row["receive"].is_object() && row["receive"]["stage"] != "claimed" {
                row["receive"] = Value::Null;
            }
            return true;
        }
        let Ok(rpc) = self.lez_read_rpc_for(d) else { return false };
        let Ok(bridge) = util::lez_account(&d.bridge_program) else { return false };
        let pre_fix = match self.relayed.pre_fix.clone().filter(|(n, _)| *n == d.name) {
            Some((_, p)) => p,
            None => {
                let Ok(Some(cfg)) = lez::bridge_config(rpc.as_ref(), &bridge) else { return false };
                let p = cfg.pre_fix();
                self.relayed.pre_fix = Some((d.name.clone(), p));
                p
            }
        };
        let Some(nf) = Self::deposit_nullifier(row, pre_fix) else { return false };
        match lez::bridge_pda_used(rpc.as_ref(), &bridge, &lez::nullifier_seed(&nf)) {
            Ok(true) if !already_claimed => {
                row["claimed"] = json!(true);
                if row["receive"].is_object() && row["receive"]["stage"] != "claimed" {
                    row["receive"] = Value::Null;
                }
                true
            }
            Ok(false) if already_claimed => {
                row["claimed"] = json!(false);
                if row["receive"]["stage"] == "claimed" {
                    row["receive"] = Value::Null;
                }
                true
            }
            _ => false,
        }
    }

    /// Where a stored deposit stands: `requested` (not in the vault yet), `deposited` (N
    /// confirmations, final in about M minutes), `final` (waiting for the bridge to record a root
    /// that includes it), `claimable`, `claimed`, or `reading` while scanning a large block range.
    pub(crate) fn receive_status_now(&mut self, id: &str) -> Result<Value, String> {
        let status_key = format!("receive_status:{id}");
        let retry_now = crate::retry::clock::now_ms();
        let eth_net = if self.cfg.eth_source == "logos_module" {
            crate::retry::ETH_MODULE_NETWORK
        } else {
            crate::retry::ETH_NETWORK
        };
        if let Some((net, rem)) = self.relayed.backoff.active(&status_key, retry_now) {
            let row = self.store().deposit(id)?;
            return Ok(self.receive_outage_view(id, &row, &net, rem));
        }
        let (mut v, nullifier_spent) = match self.receive_status_read(id) {
            Ok(ok) => {
                self.relayed.backoff.reset(&status_key);
                ok
            }
            Err(ReceiveErr::EthOutage) => {
                let row = self.store().deposit(id)?;
                let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, retry_now, eth_net, None);
                return Ok(self.receive_outage_view(id, &row, eth_net, wait_s));
            }
            Err(ReceiveErr::LezOutage(ra)) => {
                let row = self.store().deposit(id)?;
                let (_, wait_s) = self.relayed.backoff.record_failure(&status_key, retry_now, crate::retry::LEZ_NETWORK, ra);
                return Ok(self.receive_outage_view(id, &row, crate::retry::LEZ_NETWORK, wait_s));
            }
            Err(ReceiveErr::Other(e)) => return Err(e),
        };
        if v.get("reading").is_some_and(|r| !r.is_null()) {
            return Ok(v);
        }
        let base_stage = v["stage"].as_str().unwrap_or("unknown").to_owned();
        let base_text = v["text"].as_str().unwrap_or("").to_owned();
        if base_stage == "claimable" {
            let now_s = crate::delay::now_s();
            let st = crate::delay::ensure_deposit_claim_after(&self.store(), id, now_s)?;
            v["claim_after"] = json!(st.ready_at);
            v["claim_delay"] = st.to_claim_json(now_s);
            // The two words the Names app's card reads (claim_plan.rs).
            v["claim_delay"]["delay"] = json!(if st.early_override { "off" } else { "on" });
            v["claim_delay"]["claim_at"] = json!(st.ready_at);
            let (shown_stage, shown_text) = apply_receive_delay(&base_stage, &base_text, Some(st.ready_at), st.early_override, now_s);
            v["stage"] = json!(shown_stage);
            v["text"] = json!(shown_text);
        }
        // Kept with the deposit, so `receives()` lists the last known stage without a chain read.
        // Store the base stage/text without any computed "(in X)" wait so `receives()` never goes stale.
        let mut row = self.store().deposit(id)?;
        row["receive"] = json!({ "stage": base_stage, "text": base_text, "leaf": v["leaf"], "block": v["block"], "tx": v["tx"],
                                 "claimed_block": v["claimed_block"], "as_of": v["as_of"] });
        if base_stage == "claimed" {
            row["claimed"] = json!(true);
        } else if nullifier_spent == Some(false) && row["claimed"] == true && !self.local_claim_confirmed(&row) {
            row["claimed"] = json!(false);
        }
        self.store().put_deposit(row)?;
        Ok(v)
    }

    /// Plain view returned during an Ethereum or LEZ RPC outage: keeps the last saved stage and
    /// details intact without touching `positions.json` or leaking raw error text.
    fn receive_outage_view(&self, id: &str, row: &Value, network: &str, wait_s: u64) -> Value {
        let kind = row["account_kind"].as_str().unwrap_or("private").to_owned();
        let own = self.deposit_deployment(row).ok();
        let d_fallback = self.deployment();
        let dep = own.as_ref().unwrap_or(d_fallback);
        let decimals = dep.token(row["symbol"].as_str().unwrap_or_default()).map(|t| t.decimals).unwrap_or(18);
        let amount = row["denom"].as_str().and_then(|x| util::units(x).ok()).unwrap_or(0);
        let commitment = row["commitment"].as_str().and_then(|c| hex32(c).ok());
        let last = &row["receive"];
        let claimed = row["claimed"] == true || last["stage"] == "claimed";
        let base_stage = if claimed {
            "claimed"
        } else {
            last["stage"].as_str().unwrap_or("unknown")
        };
        let note = crate::retry::plain_outage_note(network, Some(wait_s));
        let base_text = last["text"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or(&note);
        let now_s = crate::delay::now_s();
        let claim_after = row["claim_after"].as_u64().filter(|&t| t > 0);
        let override_recorded = row["claim_early"] == true;
        let (stage, text) = if claimed {
            ("claimed".to_owned(), base_text.to_owned())
        } else {
            apply_receive_delay(base_stage, base_text, claim_after, override_recorded, now_s)
        };
        let claim_delay = claim_after.map(|t| {
            json!({
                "waiting": now_s < t,
                "ready_at": t,
                "delay": if override_recorded { "off" } else { "on" },
                "claim_at": t,
                "remaining_s": t.saturating_sub(now_s),
                "why": crate::delay::CLAIM_DELAY_WHY,
                "override_recorded": override_recorded,
            })
        });
        json!({
            "id": id,
            "commitment": row["commitment"],
            "compare": commitment.map_or(Value::Null, |c| crate::compare::json(&c)),
            "account": row["account"],
            "account_kind": kind,
            "amount_text": format!("{} {}", format_amount(amount, decimals), row["symbol"].as_str().unwrap_or("")),
            "network": own.as_ref().map(|o| o.network.clone()),
            "deployment": own.as_ref().map_or(Value::Null, |o| self.deployment_view(o)),
            "claim": if kind == "public" { "relayed" } else { "private" },
            "stage": stage,
            "text": text,
            "note": note,
            "busy": true,
            "leaf": last["leaf"],
            "block": last["block"],
            "tx": last["tx"],
            "confirmations": Value::Null,
            "final_in_min": Value::Null,
            "claimed_block": last["claimed_block"],
            "as_of": last["as_of"],
            "claim_after": row["claim_after"],
            "claim_delay": claim_delay,
            "reads": { "sepolia": 0, "lez": 0 },
        })
    }

    /// This install's deposits whose secret the Names Wallet makes ("Receive from Ethereum"),
    /// newest first, with the stage `receive_status` last saw: no chain or wallet read.
    pub(crate) fn receives_now(&self) -> Result<Value, String> {
        let mut list: Vec<Value> = self.store().load()?["deposits"].as_array().cloned().unwrap_or_default().into_iter().filter(|d| d["derivation"] == "names-app").collect();
        list.sort_by_key(|d| std::cmp::Reverse(d["created"].as_u64().unwrap_or(0)));
        let d = self.deployment().clone();
        let rows: Vec<Value> = list
            .iter()
            .map(|r| {
                // The deployment the deposit was made on (never guessed): its token's decimals, its label.
                let own = self.deposit_deployment(r);
                let decimals = own.as_ref().unwrap_or(&d).token(r["symbol"].as_str().unwrap_or_default()).map(|t| t.decimals).unwrap_or(18);
                let amount = r["denom"].as_str().and_then(|x| util::units(x).ok()).unwrap_or(0);
                let last = &r["receive"];
                let claimed = r["claimed"] == true || last["stage"] == "claimed";
                let now_s = crate::delay::now_s();
                let claim_after = r["claim_after"].as_u64().filter(|&t| t > 0);
                let override_recorded = r["claim_early"] == true;
                let claim_delay = claim_after.map(|t| {
                    json!({
                        "waiting": now_s < t,
                        "ready_at": t,
                        "delay": if override_recorded { "off" } else { "on" },
                        "claim_at": t,
                        "remaining_s": t.saturating_sub(now_s),
                        "why": crate::delay::CLAIM_DELAY_WHY,
                        "override_recorded": override_recorded,
                    })
                });
                let base_stage = if claimed {
                    "claimed"
                } else {
                    last["stage"].as_str().unwrap_or("unknown")
                };
                let base_text = last["text"].as_str().unwrap_or("");
                let (shown_stage, shown_text) = if claimed {
                    ("claimed".to_owned(), base_text.to_owned())
                } else {
                    apply_receive_delay(base_stage, base_text, claim_after, override_recorded, now_s)
                };
                let text_val = if last["text"].is_null() && shown_text.is_empty() {
                    Value::Null
                } else {
                    Value::from(shown_text)
                };
                json!({
                    "id": r["id"], "symbol": r["symbol"], "denom": r["denom"], "denom_text": format_amount(amount, decimals), "decimals": decimals,
                    "amount_text": format!("{} {}", format_amount(amount, decimals), r["symbol"].as_str().unwrap_or("")),
                    "account": r["account"], "account_kind": r["account_kind"], "commitment": r["commitment"], "created": r["created"], "key_index": r["key_index"],
                    "compare": r["commitment"].as_str().and_then(|c| hex32(c).ok()).map_or(Value::Null, |c| crate::compare::json(&c)),
                    "claim": if r["account_kind"] == "public" { "relayed" } else { "private" },
                    "claimed": claimed,
                    "stage": shown_stage,
                    "text": text_val, "leaf": last["leaf"], "block": last["block"], "tx": last["tx"], "claimed_block": last["claimed_block"], "as_of": last["as_of"],
                    "claim_after": claim_after,
                    "claim_delay": claim_delay,
                    "claim_early_override": override_recorded,
                    "deployment": own.as_ref().map_or(Value::Null, |o| self.deployment_view(o)),
                    "deployment_problem": own.as_ref().err().map_or(Value::Null, |e| Value::from(e.clone())),
                })
            })
            .collect();
        Ok(json!({ "receives": rows, "network": d.network, "deployment": d.name }))
    }

    /// The deposit code of stored deposit `id` again (a receive made in an earlier session):
    /// rebuilt from what this computer kept with the deposit (chain, vault, token, denomination,
    /// commitment), byte for byte the code `make_deposit_request` gave. No wallet call, no secret,
    /// no chain read. Refused, with the reason, when the stored data cannot rebuild that code
    /// (a deposit from a build that kept no vault, or a code that no longer matches): never a
    /// guessed code.
    pub(crate) fn receive_request_now(&self, id: &str) -> Result<Value, String> {
        if id.is_empty() {
            return Err("give a deposit id (from receives())".to_owned());
        }
        let row = self.store().deposit(id)?;
        let cant = |why: &str| format!("The deposit code of {id} can't be shown again: {why}. Nothing was guessed; the code is in the reply that first made it (its export text), or make a new deposit request.");
        let commitment = row["commitment"].as_str().and_then(|c| hex32(c).ok()).ok_or_else(|| cant("its commitment is not stored"))?;
        let token = row["eth_token"].as_str().and_then(|t| util::eth_address(t).ok()).ok_or_else(|| cant("its token is not stored"))?;
        let denom_index = row["denom_index"].as_u64().and_then(|i| u8::try_from(i).ok()).ok_or_else(|| cant("its denomination index is not stored"))?;
        let denom = row["denom"].as_str().and_then(|x| util::units(x).ok()).filter(|d| *d > 0).ok_or_else(|| cant("its amount is not stored"))?;
        let (Some(chain_id), Some(vault)) = (row["chain_id"].as_u64(), row["vault"].as_str().and_then(|v| util::eth_address(v).ok())) else {
            return Err(cant("it was made by an older build of this module, which did not keep the vault it was for"));
        };
        let code = crate::request::encode(chain_id, &vault, &token, denom_index, denom, &commitment)?;
        if row["request"].as_str().is_some_and(|orig| orig != code) {
            return Err(cant("the code kept with it does not match its stored details"));
        }
        let link = crate::request::url(crate::request::PAGE_URL, &code);
        // The amount in words from the deployment the deposit was made on (this one, or a built-in
        // one by name); none when that deployment doesn't list the token.
        let name = row["deployment"].as_str().unwrap_or_default();
        let dep = self.deployment_named(name);
        let t = dep.as_ref().and_then(|d| d.tokens.iter().find(|k| k.eth_token == token && d.vault == vault));
        let symbol = row["symbol"].as_str().unwrap_or_default();
        let (denom_text, amount_text) = match t {
            Some(t) => (Value::from(format_amount(denom, t.decimals)), Value::from(format!("{} {symbol}", format_amount(denom, t.decimals)))),
            None => (Value::Null, Value::Null),
        };
        let last = &row["receive"];
        let claimed = row["claimed"] == true || last["stage"] == "claimed";
        let now_s = crate::delay::now_s();
        let claim_after = row["claim_after"].as_u64().filter(|&t| t > 0);
        let base_stage = if claimed { "claimed" } else { last["stage"].as_str().unwrap_or("unknown") };
        let base_text = last["text"].as_str().unwrap_or("");
        let (shown_stage, shown_text) = if claimed {
            ("claimed".to_owned(), base_text.to_owned())
        } else {
            apply_receive_delay(base_stage, base_text, claim_after, row["claim_early"] == true, now_s)
        };
        let text_val = if last["text"].is_null() && shown_text.is_empty() {
            Value::Null
        } else {
            Value::from(shown_text)
        };
        Ok(json!({
            "id": id, "request": code, "link": link, "request_url": link, "request_qr": crate::qr::matrix(&link)?,
            "compare": crate::compare::json(&commitment), "commitment": hex0x(&commitment),
            "symbol": symbol, "denom": denom.to_string(), "denom_text": denom_text, "amount_text": amount_text, "denom_index": denom_index,
            "chain_id": chain_id, "vault": util::checksum_address(&vault), "deployment": name,
            "network": dep.as_ref().map(|d| d.network.clone()),
            "account": row["account"], "account_kind": row["account_kind"],
            "claimed": claimed,
            "stage": shown_stage,
            "text": text_val, "as_of": last["as_of"],
        }))
    }

    fn receive_status_read(&mut self, id: &str) -> Result<(Value, Option<bool>), ReceiveErr> {
        let map_eth = |e: String| -> ReceiveErr {
            if crate::retry::is_eth_outage(&e) {
                ReceiveErr::EthOutage
            } else {
                ReceiveErr::Other(e)
            }
        };
        let map_lez_prob = |p: lez::Problem| -> ReceiveErr {
            if crate::retry::is_lez_outage(&p) {
                ReceiveErr::LezOutage(p.retry_after)
            } else {
                ReceiveErr::Other(crate::retry::plain_lez_problem(&p))
            }
        };
        let row = self.store().deposit(id).map_err(ReceiveErr::Other)?;
        let commitment = hex32(row["commitment"].as_str().unwrap_or_default()).map_err(ReceiveErr::Other)?;
        let kind0 = row["account_kind"].as_str().unwrap_or("private").to_owned();
        // Read on the deployment the deposit was made on; none kept: say so, read nothing.
        let d = match self.deposit_deployment(&row) {
            Ok(d) => d,
            Err(why) => {
                return Ok((json!({
                    "id": id, "commitment": hex0x(&commitment), "compare": crate::compare::json(&commitment), "account": row["account"], "account_kind": kind0,
                    "claim": if kind0 == "public" { "relayed" } else { "private" }, "deployment": null, "network": null,
                    "stage": "unknown", "text": why, "action": "recover",
                    "leaf": null, "block": null, "tx": null, "confirmations": null, "final_in_min": null, "claimed_block": null, "as_of": now_ms(),
                    "reads": { "sepolia": 0, "lez": 0 },
                }), None));
            }
        };
        let decimals = d.token(row["symbol"].as_str().unwrap_or_default()).map(|t| t.decimals).unwrap_or(18);
        let amount = row["denom"].as_str().and_then(|x| util::units(x).ok()).unwrap_or(0);
        let kind = row["account_kind"].as_str().unwrap_or("private").to_owned();
        let mut v = json!({
            "id": id, "commitment": hex0x(&commitment), "compare": crate::compare::json(&commitment), "account": row["account"], "account_kind": kind,
            "amount_text": format!("{} {}", format_amount(amount, decimals), row["symbol"].as_str().unwrap_or("")),
            "network": d.network, "deployment": self.deployment_view(&d), "claim": if kind == "public" { "relayed" } else { "private" },
            "leaf": null, "block": null, "tx": null, "confirmations": null, "final_in_min": null, "claimed_block": null, "as_of": now_ms(),
        });
        let (events, latest, finalized, mut eth_calls) = match self.receive_events(&d).map_err(|e| {
            if e.transient {
                ReceiveErr::EthOutage
            } else {
                ReceiveErr::Other(e.message)
            }
        })? {
            ReceiveEvents::Done { events, latest, finalized, calls } => (events, latest, finalized, calls),
            ReceiveEvents::Reading { progress, calls } => {
                v["stage"] = json!("reading");
                v["reading"] = progress.to_json();
                v["text"] = json!(progress.message());
                v["reads"] = json!({ "sepolia": calls, "lez": 0 });
                return Ok((v, None));
            }
        };
        let mut lez_reads = 0u32;
        let Some(ev) = events.iter().find(|e| e.commitment == commitment).cloned() else {
            v["stage"] = json!("requested");
            v["text"] = json!("Not deposited yet: open the deposit code on the deposit page.");
            v["reads"] = json!({ "sepolia": eth_calls, "lez": lez_reads });
            return Ok((v, None));
        };
        v["leaf"] = json!(ev.leaf_index);
        v["block"] = json!(ev.block);
        if !ev.tx.is_empty() {
            v["tx"] = json!(ev.tx);
        }
        if ev.block > finalized {
            let conf = latest.saturating_sub(ev.block) + 1;
            // Sepolia's finalized block moves an epoch (32 blocks, 6.4 min) at a time: the deposit is
            // final at the jump that passes it, so count whole epochs (an upper bound), not blocks
            // (which reads "1 min" for up to an epoch; seen on the public run, 2026-11-14).
            let mins = (ev.block - finalized).div_ceil(32) * 32 * 12 / 60 + 1;
            v["stage"] = json!("deposited");
            v["confirmations"] = json!(conf);
            v["final_in_min"] = json!(mins);
            v["text"] = json!(format!("Deposited: {conf} confirmations; final on Sepolia in about {mins} min."));
            v["reads"] = json!({ "sepolia": eth_calls, "lez": lez_reads });
            return Ok((v, None));
        }
        let rpc = self.lez_read_rpc_for(&d).map_err(ReceiveErr::Other)?;
        let bridge = util::lez_account(&d.bridge_program).map_err(ReceiveErr::Other)?;
        // Claimed? From the nullifier kept with the deposit (the bridge's formula, read once).
        let pre_fix = match self.relayed.pre_fix.clone().filter(|(n, _)| *n == d.name) {
            Some((_, p)) => p,
            None => {
                lez_reads += 1;
                let p = lez::bridge_config_detailed(rpc.as_ref(), &bridge)
                    .map_err(|e| {
                        if e.transient {
                            ReceiveErr::LezOutage(e.retry_after)
                        } else {
                            ReceiveErr::Other(e.plain)
                        }
                    })?
                    .ok_or_else(|| ReceiveErr::Other(format!("There is no bridge on {} (the network may have been reset).", d.network)))?
                    .pre_fix();
                self.relayed.pre_fix = Some((d.name.clone(), p));
                p
            }
        };
        let mut nullifier_spent = None;
        let nf = Self::deposit_nullifier(&row, pre_fix);
        // A private deposit: from this computer's own record and the blocks kept here, never by
        // asking a server about the claim number before the claim is sent.
        let kept_block = if kind == "public" { None } else { self.claimed_in_kept_blocks(&row, &d) };
        let marked = row["claimed"] == true;
        if kind != "public" && (kept_block.is_some() || (marked && self.local_claim_confirmed(&row))) {
            v["stage"] = json!("claimed");
            v["claimed_block"] = kept_block.map_or(Value::Null, Value::from);
            v["text"] = json!(match kept_block {
                Some(b) => format!("Claimed in block {b} on {}.", d.network),
                None => format!("Claimed on {}.", d.network),
            });
            v["reads"] = json!({ "sepolia": eth_calls, "lez": lez_reads });
            return Ok((v, None));
        }
        if let Some(nf) = nf.filter(|_| kind == "public" || marked) {
            lez_reads += 1;
            let used = lez::bridge_pda_used(rpc.as_ref(), &bridge, &lez::nullifier_seed(&nf)).map_err(&map_lez_prob)?;
            nullifier_spent = Some(used);
            if used {
                // The block is known when this module sent the claim.
                let job = self.wstate().ok().and_then(|w| w["relayed_jobs"].as_array().and_then(|l| l.iter().rev().find(|j| j["meta"]["nullifier"] == hex0x(&nf).as_str() && j["state"] == "done").cloned()));
                v["stage"] = json!("claimed");
                v["claimed_block"] = job.as_ref().map_or(Value::Null, |j| j["block"].clone());
                v["text"] = json!(match job.as_ref().and_then(|j| j["block"].as_u64()) {
                    Some(b) => format!("Claimed in block {b} on {}.", d.network),
                    None => format!("Claimed on {}.", d.network),
                });
                v["reads"] = json!({ "sepolia": eth_calls, "lez": lez_reads });
                return Ok((v, Some(true)));
            }
        }
        // Light-client bridge (RFP-021, `attest_program` set): a deposit waits for the light
        // client's anchor on LEZ to pass Ethereum block `ev.block` (not a stand-in root PDA).
        if !d.attest_program.is_empty() {
            struct AttestState {
                anchor_block: u64,
                anchor_recorded: bool,
                next_committee_known: Option<bool>,
                beacon_slot: Option<u64>,
                updates: Option<u64>,
            }
            enum AttestReadErr {
                LezOutage(Option<u64>),
                EthOutage,
                Permanent(String),
            }
            let attest_res: Result<AttestState, AttestReadErr> = if self.cfg.cli.is_none() {
                match lez::read_light_client_counted_detailed(rpc.as_ref(), &d, &mut lez_reads) {
                    Ok(lc) => {
                        let block_num = match lc.anchor_block_number {
                            Some(n) => Ok(n),
                            None => {
                                let h = lez::hex32_text(&lc.anchor_block_hash);
                                match self.eth_for(d.chain_id).and_then(|e| e.block_by_hash(&h)) {
                                    Ok(Some(b)) => {
                                        eth_calls += 1;
                                        Ok(b.number)
                                    }
                                    Ok(None) => {
                                        eth_calls += 1;
                                        Err(AttestReadErr::Permanent("the light client's anchor block could not be found on Ethereum".to_owned()))
                                    }
                                    Err(e) if crate::retry::is_eth_outage(&e) => Err(AttestReadErr::EthOutage),
                                    Err(e) => Err(AttestReadErr::Permanent(e)),
                                }
                            }
                        };
                        block_num.map(|anchor_block| AttestState {
                            anchor_block,
                            anchor_recorded: lc.anchor_recorded,
                            next_committee_known: Some(lc.next_committee_known),
                            beacon_slot: Some(lc.beacon_slot),
                            updates: Some(lc.updates),
                        })
                    }
                    Err(e) if e.transient => Err(AttestReadErr::LezOutage(e.retry_after)),
                    Err(e) => Err(AttestReadErr::Permanent(e.plain)),
                }
            } else {
                match self.wallet_cli().and_then(|c| c.attest_show(&d.attest_program, &d.attest_instance, None)) {
                    Ok(a) => match a["latest_anchor"]["value"].as_str() {
                        Some(h) => match self.eth_for(d.chain_id).and_then(|e| e.block_by_hash(h)) {
                            Ok(Some(b)) => {
                                eth_calls += 1;
                                Ok(AttestState {
                                    anchor_block: b.number,
                                    anchor_recorded: a["latest_anchor"]["recorded"].as_bool().unwrap_or(true),
                                    next_committee_known: a["next_committee_known"].as_bool(),
                                    beacon_slot: a["finalized_slot"].as_u64(),
                                    updates: a["updates"].as_u64(),
                                })
                            }
                            Ok(None) => Err(AttestReadErr::Permanent("the light client's anchor block could not be found on Ethereum".to_owned())),
                            Err(e) if crate::retry::is_eth_outage(&e) => Err(AttestReadErr::EthOutage),
                            Err(e) => Err(AttestReadErr::Permanent(e)),
                        },
                        None => Err(AttestReadErr::Permanent("the light client has no recorded anchor yet".to_owned())),
                    },
                    Err(e) => Err(AttestReadErr::Permanent(e)),
                }
            };
            match attest_res {
                Ok(st) if ev.block > st.anchor_block => {
                    v["stage"] = json!("final");
                    v["light_client"] = json!({
                        "checked": true,
                        "anchor_block": st.anchor_block,
                        "anchor_recorded": st.anchor_recorded,
                        "beacon_slot": st.beacon_slot,
                        "updates": st.updates,
                        "waiting_for_block": ev.block,
                        "update_cadence": "about every 4 h",
                        "reason": Value::Null,
                    });
                    v["text"] = json!(format!(
                        "Final on Sepolia; waiting for the light client to pass Ethereum block {} (now at block {}; {}).",
                        ev.block, st.anchor_block, crate::guard::EVERY_4_H
                    ));
                    let age_s = latest.saturating_sub(st.anchor_block) * 12;
                    crate::guard::say_pace(&mut v, crate::guard::light_client_pace(st.beacon_slot, st.next_committee_known, age_s), age_s);
                }
                Ok(st) if !st.anchor_recorded => {
                    v["stage"] = json!("final");
                    v["light_client"] = json!({
                        "checked": true,
                        "anchor_block": st.anchor_block,
                        "anchor_recorded": false,
                        "beacon_slot": st.beacon_slot,
                        "updates": st.updates,
                        "waiting_for_block": ev.block,
                        "update_cadence": "about every 4 h",
                        "reason": "the light client's latest anchor is not recorded on Logos yet",
                    });
                    v["text"] = json!(format!(
                        "Final on Sepolia; the light client reached Ethereum block {}, waiting for its anchor to be recorded on {}.",
                        st.anchor_block, d.network
                    ));
                }
                Ok(st) => {
                    v["stage"] = json!("claimable");
                    v["light_client"] = json!({
                        "checked": true,
                        "anchor_block": st.anchor_block,
                        "anchor_recorded": true,
                        "beacon_slot": st.beacon_slot,
                        "updates": st.updates,
                        "waiting_for_block": Value::Null,
                        "update_cadence": "about every 4 h",
                        "reason": Value::Null,
                    });
                    v["text"] = json!(format!(
                        "Arrived: {} is past the light client's anchor (block {}) and ready to claim.",
                        v["amount_text"].as_str().unwrap_or(""),
                        st.anchor_block
                    ));
                    if nf.is_none() {
                        v["note"] = json!("This deposit was stored before its nullifier was kept: whether it was claimed elsewhere shows when you check its claim.");
                    }
                }
                Err(AttestReadErr::EthOutage) => return Err(ReceiveErr::EthOutage),
                Err(AttestReadErr::LezOutage(ra)) => return Err(ReceiveErr::LezOutage(ra)),
                Err(AttestReadErr::Permanent(why)) => {
                    // Genuine on-chain absences (like uninitialised light-client store) keep
                    // reporting `final` with `checked: false` instead of a fake outage note.
                    v["stage"] = json!("final");
                    v["light_client"] = json!({
                        "checked": false,
                        "anchor_block": Value::Null,
                        "waiting_for_block": ev.block,
                        "update_cadence": "about every 4 h",
                        "reason": why,
                    });
                    v["text"] = json!(format!(
                        "Final on Sepolia; waiting for the light client to pass Ethereum block {} (it updates about every 4 h; {why}).",
                        ev.block
                    ));
                }
            }
            v["reads"] = json!({ "sepolia": eth_calls, "lez": lez_reads });
            return Ok((v, nullifier_spent));
        }
        // A root the bridge recorded that includes the leaf: the newest final ones first.
        let mut recorded = false;
        for e in events.iter().rev().filter(|e| e.leaf_index >= ev.leaf_index && e.block <= finalized).take(ROOT_TRIES) {
            lez_reads += 1;
            if lez::bridge_pda_used(rpc.as_ref(), &bridge, &lez::root_seed(&e.root)).map_err(&map_lez_prob)? {
                recorded = true;
                break;
            }
        }
        if !recorded {
            v["stage"] = json!("final");
            v["text"] = json!(format!("Final on Sepolia; waiting for the bridge to record it on {} (about a minute).", d.network));
        } else {
            v["stage"] = json!("claimable");
            // A public claim on a deployment that is not the current one: does the relay still pay
            // for it? One read, only then (the relay serves one bridge).
            let relay_elsewhere = if kind == "public" && d.name != self.deployment().name {
                lez_reads += 1;
                lez::relay_info(rpc.as_ref()).ok().and_then(|i| i.bridge).filter(|b| *b != d.bridge_program)
            } else {
                None
            };
            v["text"] = json!(if let Some(other) = relay_elsewhere {
                v["relay"] = json!(false);
                format!(
                    "Arrived: {} is ready to claim on {} (an older vault). The bridge's relay now serves {} only, so this claim pays its own fee, which the Names Wallet can't send yet. It stays claimable on {}.",
                    v["amount_text"].as_str().unwrap_or(""),
                    crate::config::plain_label(&d.name),
                    if other == self.deployment().bridge_program { crate::config::plain_label(&self.deployment().name) } else { "another bridge".to_owned() },
                    crate::config::plain_label(&d.name)
                )
            } else if kind == "public" {
                format!("Arrived: {} is ready to claim (the bridge's relay pays the fee).", v["amount_text"].as_str().unwrap_or(""))
            } else {
                format!("Arrived: {} is ready to claim privately (your wallet makes a proof).", v["amount_text"].as_str().unwrap_or(""))
            });
            if nf.is_none() {
                v["note"] = json!("This deposit was stored before its nullifier was kept: whether it was claimed elsewhere shows when you check its claim.");
            }
        }
        v["reads"] = json!({ "sepolia": eth_calls, "lez": lez_reads });
        Ok((v, nullifier_spent))
    }
}
