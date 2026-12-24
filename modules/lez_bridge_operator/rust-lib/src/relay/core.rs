//! The relay's decisions, ported from `public-demo/relayer/relayer.py` (`handle`, `handle_burn`, `reconcile`,
//! `prune`, the client tags and windows, `give_back`), apart from chain access and the CLI, which come in through
//! [`Ctx`]. Times are UNIX seconds; the waits that settle a submission are LEZ blocks (see the plan's posting rule).
//!
//! What differs from the Python, on purpose:
//! - a submission not in a block after `repost_after_blocks`, with no nonce moved, becomes `stale` (the Python:
//!   `uncertain` after `STUCK_AFTER` s, then the operator's `--release`): no longer in flight, and the same claim may
//!   be posted again (`max_reposts`); a later pass still settles it from the chain;
//! - the drop evidence must hold `drop_confirm_blocks` blocks (the Python: `DROP_CONFIRM` s);
//! - a claim whose nullifier PDA reads spent is settled `submitted` even with no hash of ours in a block, and a claim
//!   with no hash whose two nonces both moved, its nullifier unspent, is `submitted` too (included and reverted, or
//!   not: either way `max_relays` decides a retry) instead of `uncertain` for the operator.

use super::crypto::{hex, hmac_sha256, unhex};
use super::text::{public_reason, scrub, text_of, truthy, tx_hex_ok, GENERIC_ERROR};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The rolling window of every cap (24 h).
pub const WINDOW: u64 = 86_400;

/// The relay's settings (config `jobs.claim_relay.relay`, defaults as `relayer.py`'s).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub payer: String,
    pub bridge: String,
    pub max_gas: u64,
    pub max_fee: u64,
    pub min_payer_balance: u128,
    pub daily_max: usize,
    pub ip_daily_max: usize,
    pub ip_daily_checks: usize,
    pub retry_after_s: u64,
    pub max_relays: u32,
    pub max_drops: u32,
    pub max_reposts: u32,
    pub busy_retry_s: u64,
    pub drop_confirm_blocks: u64,
    pub repost_after_blocks: u64,
    pub reconcile_every_s: u64,
    pub burns: bool,
    pub burn_daily_max: usize,
    pub ip_daily_burns: usize,
    pub max_tx_bytes: usize,
    pub dry_run: bool,
    /// Only deposits the fee-grants daemon lists (`desk_state` set).
    pub desk_only: bool,
}

impl Settings {
    pub fn new(payer: &str, bridge: &str) -> Self {
        Self {
            payer: payer.to_owned(),
            bridge: bridge.to_owned(),
            max_gas: 250_000,
            max_fee: 2_500_000,
            min_payer_balance: 10_000_000,
            daily_max: 100,
            ip_daily_max: 5,
            ip_daily_checks: 50,
            retry_after_s: 90,
            max_relays: 1,
            max_drops: 3,
            max_reposts: 2,
            busy_retry_s: 15,
            drop_confirm_blocks: 1,
            repost_after_blocks: 12,
            reconcile_every_s: 3,
            burns: true,
            burn_daily_max: 50,
            ip_daily_burns: 5,
            max_tx_bytes: 8192,
            dry_run: false,
            desk_only: false,
        }
    }

    /// The largest request body (characters): 20000 as before for a v2-v5 relay, more for a light-client bridge's.
    pub fn max_body(&self) -> usize {
        if self.max_tx_bytes <= 8192 {
            20_000
        } else {
            2 * self.max_tx_bytes + 4000
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Claim,
    Burn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// The "may have posted" mark: written before the CLI's submit starts.
    Pending,
    Sent,
    Submitted,
    Dropped,
    Uncertain,
    /// Not in a block after `repost_after_blocks`, no nonce moved: not in flight, may be posted again.
    Stale,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Sent => "sent",
            Status::Submitted => "submitted",
            Status::Dropped => "dropped",
            Status::Uncertain => "uncertain",
            Status::Stale => "stale",
        }
    }
}

/// One claim (keyed by its nullifier) or burn (`exit:<commitment>`), as `relayer.py`'s `nullifiers` entries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub status: Status,
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_tag: Option<String>,
    #[serde(default)]
    pub claimer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commitment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denom: Option<String>,
    #[serde(default)]
    pub max_fee: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_index: Option<Value>,
    #[serde(default)]
    pub relays: u32,
    /// Earlier relayed transactions of this claim that were included and did not apply.
    #[serde(default)]
    pub txs: Vec<String>,
    #[serde(default)]
    pub drops: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payer_nonce: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimer_nonce: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The LEZ height the drop evidence was first seen at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_seen: Option<u64>,
    /// The LEZ height after the latest post's answer (filled by the next pass when it could not be read then).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posted_at_height: Option<u64>,
    #[serde(default)]
    pub reposts: u32,
    /// Hashes of earlier posts that went stale: they may still land, so each pass looks for them too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_txs: Vec<String>,
}

impl Record {
    fn is_burn(&self) -> bool {
        self.kind.as_deref() == Some("burn")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Events {
    #[serde(default)]
    pub c: Vec<u64>,
    #[serde(default)]
    pub r: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub b: Vec<u64>,
}

impl Events {
    fn list(&mut self, kind: char) -> &mut Vec<u64> {
        match kind {
            'c' => &mut self.c,
            'r' => &mut self.r,
            _ => &mut self.b,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Window {
    #[serde(default)]
    pub relayed: Vec<u64>,
    #[serde(default)]
    pub burned: Vec<u64>,
    /// Per client tag: checks (`c`), relayed claims (`r`), relayed burns (`b`).
    #[serde(default)]
    pub ips: BTreeMap<String, Events>,
}

/// `state.json`: no client address, no secret, no transaction bytes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub nullifiers: BTreeMap<String, Record>,
    #[serde(default)]
    pub window: Window,
    /// Day keys of the client tags (UTC day → 32-byte hex), today's and yesterday's only.
    #[serde(default)]
    pub ipkeys: BTreeMap<String, String>,
    #[serde(default)]
    pub inflight: Option<String>,
}

/// `lez-bridge relay-cosign`: its `RELAY {…}` answer, or an error answer (`cli_failed`, `uncertain`).
pub trait Cosign {
    fn run(&self, tx: &str, submit: bool, kind: Kind) -> Value;
}

/// The chain reads the decisions use. A read that fails is an error, never "absent" or 0.
pub trait RelayChain {
    fn nonce(&self, account: &str) -> Result<u64, String>;
    /// The block holding the transaction, if it is in one.
    fn tx_block(&self, hash: &str) -> Result<Option<u64>, String>;
    fn height(&self) -> Result<u64, String>;
    /// Whether the claim's nullifier is spent (its PDA holds the bridge's state), after a positive control.
    fn nullifier_spent(&self, nullifier: &str) -> Result<bool, String>;
}

pub trait Store {
    fn save(&self, s: &State) -> Result<(), String>;
}

pub trait RelayLog {
    fn log(&self, event: &str, fields: Value);
}

pub trait KeySource {
    fn new_key(&self) -> Result<String, String>;
}

/// What one decision may use.
pub struct Ctx<'a> {
    pub set: &'a Settings,
    pub cli: &'a dyn Cosign,
    pub chain: &'a dyn RelayChain,
    pub store: &'a dyn Store,
    pub log: &'a dyn RelayLog,
    pub keys: &'a dyn KeySource,
    /// Commitments of desk deposits (read only when `desk_only`).
    pub desk: &'a dyn Fn() -> BTreeSet<String>,
}

impl Ctx<'_> {
    fn save(&self, s: &State) {
        if let Err(e) = self.store.save(s) {
            self.log.log("error", json!({"error": scrub(&e), "note": "state not saved"}));
        }
    }
}

fn refuse(reason: &str, retry: bool) -> Value {
    json!({"ok": false, "reason": reason, "retry": retry})
}

/// "stale nonce" in the text: the bridge app (`modules/lez_bridge/rust-lib/src/relayed.rs` `relay_refused`)
/// re-signs the same call on it once the payer's nonce moved; the CLI rebuilds.
pub fn busy(set: &Settings) -> Value {
    json!({"ok": false, "reason": "stale nonce: busy, the relay's payer has another transaction in flight; wait for it to land, then build it again and send it", "retry": true, "retry_after": set.busy_retry_s})
}

/// IPv4: the address; IPv6: its /64 (one host usually holds a whole /64); an IPv4-mapped IPv6 address is IPv4.
pub fn client_key(ip: &str) -> String {
    use std::net::{IpAddr, Ipv6Addr};
    match ip.parse::<IpAddr>() {
        Ok(IpAddr::V4(a)) => a.to_string(),
        Ok(IpAddr::V6(a)) => match a.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = a.segments();
                format!("{}/64", Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        Err(_) => ip.to_owned(),
    }
}

/// The UTC day of `t` (`YYYY-MM-DD`).
pub fn day(t: u64) -> String {
    crate::status::format_rfc3339_ms(t.saturating_mul(1000))[..10].to_owned()
}

fn int_of(v: &Value) -> Option<i128> {
    match v {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.as_i64().map(i128::from).or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

fn nonce_of(v: &Value) -> Option<u64> {
    int_of(v).and_then(|n| u64::try_from(n).ok())
}

fn remove_first(list: &mut Vec<u64>, t: u64) -> bool {
    match list.iter().position(|x| *x == t) {
        Some(i) => {
            list.remove(i);
            true
        }
        None => false,
    }
}

/// The request body: `{"tx": hex, "check_only": bool}`.
fn parse_request(body: &str, set: &Settings) -> Result<(String, bool), Value> {
    if body.chars().count() > set.max_body() {
        return Err(refuse("request too large", false));
    }
    let bad = || refuse("expected JSON {\"tx\": hex}", false);
    let req: Value = serde_json::from_str(body).map_err(|_| bad())?;
    let obj = req.as_object().ok_or_else(bad)?;
    let tx = obj.get("tx").ok_or_else(bad)?;
    let check_only = obj.get("check_only").is_some_and(truthy);
    match tx.as_str() {
        Some(t) if tx_hex_ok(t, set.max_tx_bytes) => Ok((t.to_owned(), check_only)),
        _ => Err(refuse("tx is not hex (or too long)", false)),
    }
}

/// One record's reads in a pass: the claimer's nonce, a hash of ours in a block, the nullifier spent (claims).
type PassReads = (u64, Option<(String, u64)>, Option<bool>);

/// The relay's state and its reconcile clock.
#[derive(Debug, Default)]
pub struct Relay {
    pub state: State,
    last_reconcile: Option<u64>,
}

impl Relay {
    pub fn new(state: State) -> Self {
        Self { state, last_reconcile: None }
    }

    /// At start (the module stopped between the mark and the answer): a `pending` record is `uncertain`, not posted
    /// again; the passes settle it.
    pub fn recover(&mut self, log: &dyn RelayLog) -> bool {
        let mut changed = false;
        for (key, g) in self.state.nullifiers.iter_mut() {
            if g.status == Status::Pending {
                g.status = Status::Uncertain;
                changed = true;
                log.log("UNCERTAIN", json!({"nullifier": key, "note": "pending at start; not resent; settled from the chain"}));
            }
        }
        changed
    }

    /// [today's tag, yesterday's tag] of a client key: HMAC under the day's key. New events go under today's; a
    /// rolling 24 h window finds every event under one of the two.
    fn tags(&mut self, keys: &dyn KeySource, key: &str, now: u64) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        let today = day(now);
        for d in [today.clone(), day(now.saturating_sub(WINDOW))] {
            let k = match self.state.ipkeys.get(&d) {
                Some(k) => Some(k.clone()),
                None if d == today => {
                    let k = keys.new_key()?;
                    self.state.ipkeys.insert(d.clone(), k.clone());
                    Some(k)
                }
                None => None,
            };
            if let Some(k) = k {
                let t = hex(&hmac_sha256(&unhex(&k).map_err(|_| "a day key is not hex".to_owned())?, key.as_bytes()))
                    [..20]
                    .to_owned();
                if !out.contains(&t) {
                    out.push(t);
                }
            }
        }
        Ok(out)
    }

    /// Drops events older than the window, empty clients, day keys older than yesterday, and the client tag of
    /// final or old records.
    pub fn prune(&mut self, now: u64) {
        let cut = now.saturating_sub(WINDOW);
        let w = &mut self.state.window;
        w.relayed.retain(|t| *t > cut);
        w.burned.retain(|t| *t > cut);
        w.ips.retain(|_, e| {
            e.c.retain(|t| *t > cut);
            e.r.retain(|t| *t > cut);
            e.b.retain(|t| *t > cut);
            !(e.c.is_empty() && e.r.is_empty() && e.b.is_empty())
        });
        let keep = [day(now), day(now.saturating_sub(WINDOW))];
        self.state.ipkeys.retain(|d, _| keep.contains(d));
        for g in self.state.nullifiers.values_mut() {
            if g.ip_tag.is_some() && (matches!(g.status, Status::Submitted | Status::Dropped) || g.at <= cut) {
                g.ip_tag = None;
            }
        }
    }

    fn count(&self, tags: &[String], kind: char, now: u64) -> usize {
        let cut = now.saturating_sub(WINDOW);
        tags.iter()
            .filter_map(|t| self.state.window.ips.get(t))
            .map(|e| match kind {
                'c' => &e.c,
                'r' => &e.r,
                _ => &e.b,
            })
            .map(|l| l.iter().filter(|x| **x > cut).count())
            .sum()
    }

    fn add_event(&mut self, tag: &str, kind: char, t: u64) {
        self.state.window.ips.entry(tag.to_owned()).or_default().list(kind).push(t);
    }

    /// Undoes the counters of a submission that never went out or was never included. A dropped burn gives back
    /// only the global slot (`keep_client`): its exit key is the sender's choice, so only the client's own daily
    /// count bounds how often one sender can make burns that are dropped.
    fn give_back(&mut self, g: &mut Record, keep_client: bool) {
        let Some(t) = g.counted_at else { return };
        let (win, kind) = if g.is_burn() {
            (&mut self.state.window.burned, 'b')
        } else {
            (&mut self.state.window.relayed, 'r')
        };
        remove_first(win, t);
        if !keep_client {
            if let Some(e) = g.ip_tag.as_ref().and_then(|tag| self.state.window.ips.get_mut(tag)) {
                remove_first(e.list(kind), t);
            }
        }
        g.counted_at = None;
    }

    /// The in-flight mark points at nothing a pass can still settle (never blocks for good).
    fn stale_inflight(&self) -> bool {
        match &self.state.inflight {
            None => false,
            Some(nf) => match self.state.nullifiers.get(nf) {
                None => true,
                Some(g) => {
                    !matches!(g.status, Status::Pending | Status::Sent | Status::Uncertain) || g.payer_nonce.is_none()
                }
            },
        }
    }

    /// Settles the relay's own submissions that are not final, from chain evidence only (see the module comment and
    /// the plan). A failed read changes nothing (fail closed).
    pub fn reconcile(&mut self, cx: &Ctx, now: u64, force: bool) {
        let set = cx.set;
        if !force && self.last_reconcile.is_some_and(|t| now.saturating_sub(t) < set.reconcile_every_s) {
            return;
        }
        self.last_reconcile = Some(now);
        let todo: Vec<String> = self
            .state
            .nullifiers
            .iter()
            .filter(|(_, g)| {
                matches!(g.status, Status::Sent | Status::Uncertain | Status::Stale) && g.payer_nonce.is_some()
            })
            .map(|(k, _)| k.clone())
            .collect();
        if todo.is_empty() {
            if self.stale_inflight() {
                self.state.inflight = None;
                cx.save(&self.state);
            }
            return;
        }
        let pn = match cx.chain.nonce(&set.payer) {
            Ok(n) => n,
            Err(e) => {
                cx.log.log("reconcile", json!({"note": "chain read failed", "error": scrub(&e)}));
                return;
            }
        };
        let height = match cx.chain.height() {
            Ok(h) => h,
            Err(e) => {
                cx.log.log("reconcile", json!({"note": "height read failed", "error": scrub(&e)}));
                return;
            }
        };
        let mut changed = false;
        for key in todo {
            let mut g = self.state.nullifiers[&key].clone();
            let (Some(p0), Some(c0)) = (g.payer_nonce, g.claimer_nonce) else { continue };
            let read = (|| -> Result<PassReads, String> {
                let cn = cx.chain.nonce(&g.claimer)?;
                let mut blk = None;
                for h in g.tx_hash.iter().chain(g.stale_txs.iter()) {
                    if let Some(b) = cx.chain.tx_block(h)? {
                        blk = Some((h.clone(), b));
                        break;
                    }
                }
                let spent = if g.is_burn() || blk.is_some() { None } else { Some(cx.chain.nullifier_spent(&key)?) };
                Ok((cn, blk, spent))
            })();
            let (cn, blk, spent) = match read {
                Ok(x) => x,
                Err(e) => {
                    cx.log.log("reconcile", json!({"nullifier": key, "note": "chain read failed", "error": scrub(&e)}));
                    continue;
                }
            };
            let (pm, cm) = (pn > p0, cn > c0);
            if let Some((h, b)) = blk {
                g.status = Status::Submitted;
                g.block = Some(b);
                g.tx_hash = Some(h.clone());
                g.ip_tag = None;
                g.drop_seen = None;
                g.stale_txs.clear();
                cx.log.log("INCLUDED", json!({"nullifier": key, "tx": h, "block": b}));
            } else if spent == Some(true) {
                g.status = Status::Submitted;
                g.reason = Some("the nullifier is spent: the claim landed".into());
                g.ip_tag = None;
                g.drop_seen = None;
                g.stale_txs.clear();
                cx.log.log("LANDED", json!({"nullifier": key, "note": "the nullifier is spent; no hash of ours in a block"}));
            } else if (g.tx_hash.is_some() && (pm || cm)) || (g.tx_hash.is_none() && pm != cm) {
                // A nonce it carries is spent by another transaction, so it can never be included, and it was not
                // charged. Without a hash, only one nonce moving says the same (had it landed, both would have
                // moved). The evidence must still hold `drop_confirm_blocks` blocks later.
                let seen = *g.drop_seen.get_or_insert(height);
                if height.saturating_sub(seen) < set.drop_confirm_blocks {
                    self.state.nullifiers.insert(key, g);
                    changed = true;
                    continue;
                }
                let keep_client = g.is_burn();
                self.give_back(&mut g, keep_client);
                let drops = g.drops + 1;
                let dropped_tx = g.tx_hash.clone();
                if let Some(last) = g.txs.pop() {
                    // an earlier relayed claim of this deposit was included (and reverted)
                    g.status = Status::Submitted;
                    g.tx_hash = Some(last);
                    g.relays = g.relays.saturating_sub(1).max(1);
                    g.at = now.saturating_sub(set.retry_after_s);
                } else {
                    g.status = Status::Dropped;
                    g.tx_hash = None;
                    g.relays = g.relays.saturating_sub(1);
                }
                g.drops = drops;
                g.payer_nonce = None;
                g.claimer_nonce = None;
                g.reason = None;
                g.drop_seen = None;
                g.stale_txs.clear();
                cx.log.log(
                    "DROPPED",
                    json!({"nullifier": key, "tx": dropped_tx, "drops": drops, "note": "never included; counters given back"}),
                );
            } else if pm && cm {
                // No hash (the CLI died) and both nonces moved.
                if g.is_burn() {
                    g.status = Status::Uncertain;
                    g.payer_nonce = None;
                    cx.log.log("UNCERTAIN", json!({"nullifier": key, "note": "both nonces moved; the sender starts a new send-back if it did not apply"}));
                } else {
                    g.status = Status::Submitted;
                    g.reason = Some("both nonces moved without a known hash; the nullifier is unspent".into());
                    g.ip_tag = None;
                    g.stale_txs.clear();
                    cx.log.log("SUBMITTED", json!({"nullifier": key, "note": "both nonces moved, no hash, the nullifier unspent: counted as relayed"}));
                }
            } else if g.posted_at_height.is_none() {
                g.posted_at_height = Some(height);
                self.state.nullifiers.insert(key, g);
                changed = true;
                continue;
            } else if g.status != Status::Stale
                && g.posted_at_height.is_some_and(|p| height.saturating_sub(p) >= set.repost_after_blocks)
            {
                g.status = Status::Stale;
                g.reason = Some(format!("not in a block after {} blocks; nonces unchanged", set.repost_after_blocks));
                cx.log.log("STALE", json!({"nullifier": key, "tx": g.tx_hash, "note": "not in a block, nonces unchanged: no longer in flight; it may be posted again"}));
            } else {
                continue;
            }
            if self.state.inflight.as_deref() == Some(key.as_str()) {
                self.state.inflight = None;
            }
            self.state.nullifiers.insert(key, g);
            changed = true;
        }
        if self.stale_inflight() {
            self.state.inflight = None;
            changed = true;
        }
        if changed {
            cx.save(&self.state);
        }
    }

    /// The shared front of a claim and a burn: shape, prune, reconcile, busy, the check cap. The client's tags, or
    /// the reply that ends the request.
    fn front(&mut self, cx: &Ctx, body: &str, ip: &str, now: u64, kind: Kind) -> Result<(String, bool, Vec<String>), Value> {
        let (tx, check_only) = parse_request(body, cx.set)?;
        self.prune(now);
        self.reconcile(cx, now, false);
        if !check_only && self.state.inflight.is_some() {
            return Err(busy(cx.set)); // before any counter: a busy answer costs the client nothing
        }
        let tg = self.tags(cx.keys, &client_key(ip), now).map_err(|e| {
            cx.log.log("error", json!({"error": scrub(&e)}));
            refuse(GENERIC_ERROR, true)
        })?;
        let k = if kind == Kind::Burn { json!("burn") } else { Value::Null };
        if self.count(&tg, 'c', now) >= cx.set.ip_daily_checks {
            cx.log.log("refused", json!({"ip": tg[0], "kind": k, "reason": "checks per client per 24 h"}));
            return Err(refuse("too many requests from this address in 24 h", false));
        }
        self.add_event(&tg[0], 'c', now);
        cx.save(&self.state);
        Ok((tx, check_only, tg))
    }

    /// One `POST /relay` (a claim).
    pub fn handle(&mut self, cx: &Ctx, body: &str, ip: &str, now: u64) -> Value {
        let set = cx.set;
        let (tx, check_only, tg) = match self.front(cx, body, ip, now, Kind::Claim) {
            Ok(x) => x,
            Err(reply) => return reply,
        };
        if !check_only {
            if self.state.window.relayed.len() >= set.daily_max {
                cx.log.log("refused", json!({"ip": tg[0], "reason": "24 h cap"}));
                return refuse("the relay's 24 h cap is reached; try later or pay the fee yourself", false);
            }
            if self.count(&tg, 'r', now) >= set.ip_daily_max {
                cx.log.log("refused", json!({"ip": tg[0], "reason": "claims per client per 24 h"}));
                return refuse("too many relayed claims from this address in 24 h", false);
            }
        }
        let checked = cx.cli.run(&tx, false, Kind::Claim);
        if !truthy(&checked["ok"]) {
            cx.log.log("refused", json!({"ip": tg[0], "stage": "check", "reason": scrub(&text_of(&checked["reason"])), "detail": scrub(&text_of(&checked["detail"]))}));
            return json!({"ok": false, "reason": public_reason(&checked["reason"]), "retry": truthy(&checked["retry"])});
        }
        let (Some(nf), Some(c)) = (checked["nullifier"].as_str(), checked["commitment"].as_str()) else {
            cx.log.log("error", json!({"error": "the CLI's check answer has no nullifier or commitment"}));
            return refuse(GENERIC_ERROR, true);
        };
        let (nf, c) = (nf.to_owned(), c.to_lowercase());
        let g = self.state.nullifiers.get(&nf).cloned();
        if let Some(g) = &g {
            if g.drops >= set.max_drops && matches!(g.status, Status::Submitted | Status::Dropped) {
                cx.log.log("refused", json!({"ip": tg[0], "nullifier": nf, "reason": "dropped too often", "drops": g.drops}));
                return refuse(&format!("this claim's relayed transactions were dropped {} times; pay its fee yourself", g.drops), false);
            }
            match g.status {
                Status::Submitted => {
                    // The check passed, so the nullifier is still unspent: the earlier relayed claim was included and
                    // did not apply (reverted). One retry, once it has had time to land.
                    if now.saturating_sub(g.at) < set.retry_after_s || g.relays >= set.max_relays {
                        cx.log.log("refused", json!({"ip": tg[0], "nullifier": nf, "reason": "already relayed", "tx": g.tx_hash, "relays": g.relays}));
                        return refuse(&format!("this claim was already relayed (tx {}); pay its fee yourself if it did not apply", g.tx_hash.as_deref().unwrap_or("None")), false);
                    }
                    cx.log.log("retry", json!({"nullifier": nf, "tx": g.tx_hash, "note": "earlier relayed claim did not apply (nullifier unspent)"}));
                }
                Status::Dropped => {}
                Status::Sent => return busy(set),
                Status::Stale => {
                    if let Some(r) = self.repost_refusal(cx, g, &nf, &tg[0]) {
                        return r;
                    }
                }
                Status::Pending | Status::Uncertain => {
                    cx.log.log("refused", json!({"ip": tg[0], "nullifier": nf, "reason": format!("earlier relay {}", g.status.as_str())}));
                    return refuse(&format!("an earlier relay of this claim is {}; the operator checks it", g.status.as_str()), false);
                }
            }
        }
        if set.desk_only && !(cx.desk)().contains(&c) {
            cx.log.log("refused", json!({"ip": tg[0], "nullifier": nf, "commitment": c, "reason": "not a desk deposit"}));
            return refuse("the relay pays only for deposits made through the deposit page (they paid the bridge fee)", false);
        }
        if let Some(r) = self.floor_refusal(cx, &checked) {
            return r;
        }
        if check_only || set.dry_run {
            cx.log.log("checked", json!({"ip": tg[0], "nullifier": nf, "commitment": c, "claimer": checked["claimer"], "gas": checked["gas_limit"], "max_fee": checked["max_fee"], "cycles": checked["cycles"], "dry_run": set.dry_run}));
            return json!({"ok": true, "checked": true});
        }
        // The nonces the transaction carries (the check compared them with the chain just now).
        let claimer = text_of(&checked["claimer"]);
        let nonces = (|| -> Result<(u64, u64), String> {
            let pn = match checked.get("payer_nonce") {
                Some(v) => nonce_of(v).ok_or("payer_nonce is not a number")?,
                None => cx.chain.nonce(&set.payer)?,
            };
            let cn = match checked.get("claimer_nonce") {
                Some(v) => nonce_of(v).ok_or("claimer_nonce is not a number")?,
                None => cx.chain.nonce(&claimer)?,
            };
            Ok((pn, cn))
        })();
        let (pn, cn) = match nonces {
            Ok(x) => x,
            Err(e) => {
                cx.log.log("refused", json!({"ip": tg[0], "nullifier": nf, "reason": "nonces unreadable", "error": scrub(&e)}));
                return refuse(GENERIC_ERROR, true);
            }
        };
        let rec = new_record(g.as_ref(), Kind::Claim, now, &tg[0], &claimer, &checked, pn, cn);
        let rec = Record { commitment: Some(c.clone()), leaf_index: Some(checked["leaf_index"].clone()), ..rec };
        self.post(cx, &tx, &nf, rec, g, &tg[0], Kind::Claim, now, &checked)
    }

    /// One `POST /relay/burn` (a public burn to this bridge): the same order of checks as a claim, its own caps.
    pub fn handle_burn(&mut self, cx: &Ctx, body: &str, ip: &str, now: u64) -> Value {
        let set = cx.set;
        if !set.burns {
            return refuse("this relay pays for claims only, not burns", false);
        }
        let (tx, check_only, tg) = match self.front(cx, body, ip, now, Kind::Burn) {
            Ok(x) => x,
            Err(reply) => return reply,
        };
        if !check_only {
            if self.state.window.burned.len() >= set.burn_daily_max {
                cx.log.log("refused", json!({"ip": tg[0], "kind": "burn", "reason": "24 h burn cap"}));
                return refuse("the relay's 24 h cap for burns is reached; try later or pay the fee yourself", false);
            }
            if self.count(&tg, 'b', now) >= set.ip_daily_burns {
                cx.log.log("refused", json!({"ip": tg[0], "kind": "burn", "reason": "burns per client per 24 h"}));
                return refuse("too many relayed burns from this address in 24 h", false);
            }
        }
        let checked = cx.cli.run(&tx, false, Kind::Burn);
        if !truthy(&checked["ok"]) {
            cx.log.log("refused", json!({"ip": tg[0], "kind": "burn", "stage": "check", "reason": scrub(&text_of(&checked["reason"])), "detail": scrub(&text_of(&checked["detail"]))}));
            return json!({"ok": false, "reason": public_reason(&checked["reason"]), "retry": truthy(&checked["retry"])});
        }
        let exit = match (checked["kind"].as_str(), checked["exit_commitment"].as_str()) {
            (Some("burn"), Some(e)) => e.to_owned(),
            _ => {
                cx.log.log("refused", json!({"ip": tg[0], "kind": "burn", "reason": "the CLI's answer is not a burn's"}));
                return refuse(GENERIC_ERROR, false);
            }
        };
        let key = format!("exit:{}", exit.to_lowercase());
        let g = self.state.nullifiers.get(&key).cloned();
        if let Some(g) = &g {
            if g.drops >= set.max_drops && g.status == Status::Dropped {
                return refuse(&format!("this burn's relayed transactions were dropped {} times; pay its fee yourself", g.drops), false);
            }
            match g.status {
                Status::Submitted => {
                    cx.log.log("refused", json!({"ip": tg[0], "kind": "burn", "exit": key, "reason": "already relayed", "tx": g.tx_hash}));
                    return refuse(&format!("this burn was already relayed (tx {}); if it did not apply, nothing was burned: start a new send-back (a new exit)", g.tx_hash.as_deref().unwrap_or("None")), false);
                }
                Status::Sent => return busy(set),
                Status::Dropped => {}
                Status::Stale => {
                    if let Some(r) = self.repost_refusal(cx, g, &key, &tg[0]) {
                        return r;
                    }
                }
                Status::Pending | Status::Uncertain => {
                    return refuse(&format!("an earlier relay of this burn is {}; the operator checks it", g.status.as_str()), false);
                }
            }
        }
        if let Some(r) = self.floor_refusal(cx, &checked) {
            return r;
        }
        if check_only || set.dry_run {
            cx.log.log("checked", json!({"ip": tg[0], "kind": "burn", "exit": key, "burner": checked["burner"], "gas": checked["gas_limit"], "max_fee": checked["max_fee"], "dry_run": set.dry_run}));
            return json!({"ok": true, "checked": true});
        }
        let (Some(pn), Some(cn)) = (nonce_of(&checked["payer_nonce"]), nonce_of(&checked["burner_nonce"])) else {
            return refuse(GENERIC_ERROR, true);
        };
        let burner = text_of(&checked["burner"]);
        let rec = new_record(g.as_ref(), Kind::Burn, now, &tg[0], &burner, &checked, pn, cn);
        let rec = Record {
            exit: Some(exit),
            denom: checked["denom"].as_str().map(str::to_owned),
            relays: 1,
            txs: Vec::new(),
            ..rec
        };
        self.post(cx, &tx, &key, rec, g, &tg[0], Kind::Burn, now, &checked)
    }

    /// A stale record may be posted again `max_reposts` times.
    fn repost_refusal(&self, cx: &Ctx, g: &Record, key: &str, tag: &str) -> Option<Value> {
        if g.reposts >= cx.set.max_reposts {
            cx.log.log("refused", json!({"ip": tag, "nullifier": key, "reason": "stale, posted again too often", "reposts": g.reposts}));
            return Some(refuse(
                &format!("this relayed transaction is still not in a block after {} more posts; pay its fee yourself", g.reposts),
                false,
            ));
        }
        cx.log.log("repost", json!({"nullifier": key, "tx": g.tx_hash, "note": "stale: not in a block, nonces unchanged; at most one post can land"}));
        None
    }

    fn floor_refusal(&self, cx: &Ctx, checked: &Value) -> Option<Value> {
        let (Some(balance), Some(fee)) = (int_of(&checked["payer_balance"]), int_of(&checked["max_fee"])) else {
            cx.log.log("error", json!({"error": "the CLI's check answer has no payer_balance or max_fee"}));
            return Some(refuse(GENERIC_ERROR, true));
        };
        let floor = i128::try_from(cx.set.min_payer_balance).unwrap_or(i128::MAX);
        if balance - fee < floor {
            cx.log.log("STOP", json!({"reason": format!("payer balance {balance} would fall under the floor {floor}")}));
            return Some(refuse("the relay is out of funds; try later or pay the fee yourself", false));
        }
        None
    }

    /// The intent on disk, then the CLI's submit, then its answer recorded. `prev` is the record before this post.
    #[allow(clippy::too_many_arguments)]
    fn post(
        &mut self,
        cx: &Ctx,
        tx: &str,
        key: &str,
        rec: Record,
        prev: Option<Record>,
        tag: &str,
        kind: Kind,
        now: u64,
        checked: &Value,
    ) -> Value {
        let before = self.state.clone();
        let burn = kind == Kind::Burn;
        self.state.nullifiers.insert(key.to_owned(), rec);
        if burn {
            self.state.window.burned.push(now);
        } else {
            self.state.window.relayed.push(now);
        }
        self.add_event(tag, if burn { 'b' } else { 'r' }, now);
        self.state.inflight = Some(key.to_owned());
        // the "may have posted" mark is on disk before the payer signs; without it nothing is posted
        if let Err(e) = cx.store.save(&self.state) {
            self.state = before;
            cx.log.log("error", json!({"nullifier": key, "error": scrub(&e), "note": "intent not saved: nothing posted"}));
            return refuse(GENERIC_ERROR, true);
        }
        let sent = cx.cli.run(tx, true, kind);
        let after = cx.chain.height().ok();
        let k = if burn { json!("burn") } else { Value::Null };
        let mut g = self.state.nullifiers[key].clone();
        if truthy(&sent["ok"]) && sent["tx_hash"].as_str().is_some_and(|h| !h.is_empty()) {
            let h = sent["tx_hash"].as_str().unwrap_or_default().to_owned();
            g.status = Status::Sent;
            g.tx_hash = Some(h.clone());
            g.at = now;
            g.posted_at_height = after;
            self.state.nullifiers.insert(key.to_owned(), g);
            cx.save(&self.state);
            cx.log.log("SENT", json!({"ip": tag, "kind": k, "nullifier": key, "claimer": checked["claimer"], "burner": checked["burner"], "tx": h, "gas": sent["gas_limit"], "max_fee": sent["max_fee"], "cycles": sent["cycles"]}));
            return json!({"ok": true, "tx_hash": h});
        }
        if truthy(&sent["cli_failed"]) || truthy(&sent["uncertain"]) {
            // The answer was lost: the transaction may be in the mempool. It keeps the payer busy until a pass
            // settles it, or it goes stale.
            g.status = Status::Uncertain;
            g.reason = Some(scrub(&text_of(&sent["reason"])));
            g.tx_hash = sent["tx_hash"].as_str().filter(|h| !h.is_empty()).map(str::to_owned);
            g.at = now;
            g.posted_at_height = after;
            self.state.nullifiers.insert(key.to_owned(), g);
            cx.save(&self.state);
            cx.log.log("UNCERTAIN", json!({"kind": k, "nullifier": key, "tx": sent["tx_hash"], "reason": scrub(&text_of(&sent["reason"])), "detail": scrub(&text_of(&sent["detail"])), "note": "settled from the chain"}));
            return refuse("the relay could not confirm the submission; the operator checks it", false);
        }
        // refused at the second check (e.g. the payer's nonce moved): nothing was sent
        self.give_back(&mut g, false);
        match prev {
            Some(p) => {
                self.state.nullifiers.insert(key.to_owned(), p);
            }
            None => {
                self.state.nullifiers.remove(key);
            }
        }
        self.state.inflight = None;
        cx.save(&self.state);
        cx.log.log("refused", json!({"ip": tag, "kind": k, "stage": "submit", "nullifier": key, "reason": scrub(&text_of(&sent["reason"])), "detail": scrub(&text_of(&sent["detail"]))}));
        json!({"ok": false, "reason": public_reason(&sent["reason"]), "retry": truthy(&sent["retry"])})
    }
}

/// The `pending` record of a new post, from the earlier one (`prev`) if any.
#[allow(clippy::too_many_arguments)]
fn new_record(prev: Option<&Record>, kind: Kind, now: u64, tag: &str, claimer: &str, checked: &Value, pn: u64, cn: u64) -> Record {
    let reposting = prev.is_some_and(|g| g.status == Status::Stale);
    let relays = prev.map_or(0, |g| g.relays) + 1;
    let mut txs = prev.map(|g| g.txs.clone()).unwrap_or_default();
    let mut stale_txs = Vec::new();
    if let Some(g) = prev {
        if reposting {
            stale_txs = g.stale_txs.clone();
            stale_txs.extend(g.tx_hash.clone());
        } else if let Some(h) = &g.tx_hash {
            txs.push(h.clone());
        }
    }
    Record {
        kind: (kind == Kind::Burn).then(|| "burn".to_owned()),
        status: Status::Pending,
        at: now,
        counted_at: Some(now),
        ip_tag: Some(tag.to_owned()),
        claimer: claimer.to_owned(),
        commitment: None,
        exit: None,
        denom: None,
        max_fee: text_of(&checked["max_fee"]),
        leaf_index: None,
        relays,
        txs,
        drops: prev.map_or(0, |g| g.drops),
        payer_nonce: Some(pn),
        claimer_nonce: Some(cn),
        tx_hash: None,
        block: None,
        reason: None,
        drop_seen: None,
        posted_at_height: None,
        reposts: prev.map_or(0, |g| g.reposts) + u32::from(reposting),
        stale_txs,
    }
}

/// Commitments of desk deposits (they paid the bridge fee), from the fee-grants daemon's `state.json`; any failure
/// is the empty set (so `desk_only` refuses).
pub fn desk_commitments(path: &std::path::Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else { return BTreeSet::new() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return BTreeSet::new() };
    v["events"]
        .as_object()
        .map(|o| o.iter().filter(|(_, ev)| !truthy(&ev["refused"])).map(|(c, _)| c.to_lowercase()).collect())
        .unwrap_or_default()
}

/// The header hash of block 1 from a `getBlock [1]` answer: base64 of the borsh block (header = block_id u64,
/// prev_block_hash [32], hash [32], timestamp u64, so the hash is bytes 40..72), never a hash of the whole answer
/// (it carries `bedrock_status`, which changes as the block finalizes). `None` for another shape.
pub fn genesis_hash(block: &Value) -> Option<String> {
    match block {
        Value::Object(_) => block["header"]["hash"].as_str().map(str::to_owned),
        Value::String(s) => {
            let raw = crate::outbound::prep::base64_decode(s).ok()?;
            (raw.len() >= 72 && raw[..8] == 1u64.to_le_bytes()).then(|| hex(&raw[40..72]))
        }
        _ => None,
    }
}

/// `relay-chain.json`: the chain a payer key is bound to (review M2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub payer: String,
    pub channel_id: String,
    #[serde(default)]
    pub genesis: Option<String>,
    #[serde(default)]
    pub bound_at: Option<String>,
}

/// `None` if the payer is bound to this chain, else why the relay must not start.
pub fn binding_problem(b: Option<&Binding>, payer: &str, channel: &str, genesis: Option<&str>, path: &str) -> Option<String> {
    let Some(b) = b else {
        return Some(format!(
            "the payer has no chain binding ({path}): a relay payer must be a NEW key for this chain; make one, fund it, \
             then start the job once with \"bind_payer\": true"
        ));
    };
    if b.payer != payer {
        return Some(format!("the binding in {path} names payer {}, not the configured payer {payer}", b.payer));
    }
    // the channel id always; the genesis hash when both sides could read it
    let genesis_differs = matches!((b.genesis.as_deref(), genesis), (Some(x), Some(y)) if x != y);
    if b.channel_id != channel || genesis_differs {
        return Some(format!(
            "this payer key is bound to another chain (channel {}, genesis {}; this chain: {channel}, {}). A co-signed \
             claim carries no chain id, so a payer used on one chain must never be funded on another: make a NEW payer key",
            b.channel_id,
            b.genesis.as_deref().unwrap_or("None"),
            genesis.unwrap_or("None")
        ));
    }
    None
}
