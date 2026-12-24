// SPDX-License-Identifier: MIT OR Apache-2.0
//! LEZ through the Logos module `lez_core` 0.8.1 (LEZ v0.4.1), with the wallet opened
//! `force_rpc = true`. `lez_core` publishes no contract, so the module uses its own interface
//! (`lez_core.lidl`, an optional dependency through `dependency_overrides`).
//!
//! Sends need a lez_core with logos-execution-zone-module PR #90 (c4a403de; 5abb440364 still pins
//! LEZ v0.4.1 and still says "0.8.1"). 55c5bda9 never sets a mention's `authorizes` flag, so the
//! wallet strips the operator's authorization from every transaction (see [`LezArgs`]).
//!
//! `get_account_public(id)` answers `{"nonce":"<dec>","actor_states":[{"program":"<64 hex>",
//! "data":"<hex>"}, …]}`; the entry of program `00…00` holds the native balance (u128,
//! little-endian). On ANY failure `lez_core` answers the empty string: no wallet open ("Null
//! wallet handle"), a network error, and an account the sequencer does not hold all look the same.
//! So an empty answer is always an error here, never "no state" and never "balance 0"; only
//! [`LezChain::state`] turns it into "absent", for an account that is neither the config nor the
//! store, after a positive control in the same call (the config PDA reads non-empty).

use lc_follower::codec;
use lc_follower::engine::{Chain, Fail};

/// The calls this module makes to `lez_core` (a stand-in in tests). Each is a module call with a
/// timeout; `Err` is the host's error for the call itself.
pub trait LezCore: Send + Sync {
    fn get_account_public(&self, id_hex: &str) -> Result<String, String>;
    fn get_balance(&self, id_hex: &str, is_public: bool) -> Result<String, String>;
    fn current_block_height(&self) -> Result<i64, String>;
    fn open(&self, config_path: &str, storage_path: &str, password: &str) -> Result<i64, String>;
    fn send_generic_public_transaction(&self, tx: &PublicTx, dry_run: bool) -> Result<String, String>;
    fn poll_transaction_status(&self, tx_hash: &str) -> Result<bool, String>;
    /// The opened wallet's accounts: `[{"account_id": "<64 hex>", "is_public": bool}, …]`
    /// (`[]` with no wallet open, or on a wallet error).
    fn list_accounts(&self) -> Result<serde_json::Value, String>;
}

/// lez_core's error text with where to look: lez_core answers most failures with "wallet FFI
/// error N" only, and writes the reason to its own log (the daemon's log, a `lez_core` line).
pub fn lez_failure(call: &str, text: &str) -> String {
    let text = text.trim();
    let text = if text.is_empty() { "no error text" } else { text };
    if text.contains("wallet FFI error") {
        format!("lez_core {call} failed: {text}; lez_core's own log line (in the daemon's log) has the reason")
    } else {
        format!("lez_core {call} failed: {text}")
    }
}

/// The public accounts of a `list_accounts` answer (the array, or the array as JSON text).
pub fn parse_account_list(v: &serde_json::Value) -> Result<Vec<[u8; 32]>, String> {
    let owned;
    let v = match v.as_str() {
        Some(t) => {
            owned = serde_json::from_str::<serde_json::Value>(t).map_err(|e| format!("lez_core list_accounts: not JSON ({e})"))?;
            &owned
        }
        None => v,
    };
    let list = v.as_array().ok_or("lez_core list_accounts: not a list")?;
    let mut out = Vec::new();
    for e in list {
        let id = ["account_id", "accountId", "id"].iter().find_map(|k| e[*k].as_str()).ok_or("lez_core list_accounts: an entry without account_id")?;
        let public = ["is_public", "isPublic"].iter().find_map(|k| e[*k].as_bool()).ok_or("lez_core list_accounts: an entry without is_public")?;
        if public {
            out.push(hex32(id, "lez_core list_accounts: account_id")?);
        }
    }
    Ok(out)
}

/// `get_balance`'s second argument for a public account. lez_core 0.8.1 passes it to
/// `wallet_ffi_get_balance(…, is_public)`: `true` asks the sequencer for a public account,
/// `false` reads a private account from the wallet's storage (open question in the plan: the
/// brief said `false`).
pub const BALANCE_IS_PUBLIC: bool = true;

/// The native balance's program: 32 zero bytes.
pub const NATIVE: [u8; 32] = [0; 32];

/// One `send_generic_public_transaction`: mentions (account ids with their signing flag and the
/// program whose actor state each selects), the root mention, the message bytes, the payer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicTx {
    pub accounts: Vec<Mention>,
    pub root_mention: u64,
    pub message: Vec<u8>,
    /// The fee payer (64 hex): always the operator, so lez_core never picks one. Empty would let
    /// the wallet take the first funded signing mention, as the CLI's `send_tx(…, None)`.
    pub payer_hex: String,
    pub fee_params_json: String,
}

/// The eight arguments of lez_core's `send_generic_public_transaction`, in its order, exactly as
/// [`crate::host::HostLez`] passes them.
///
/// lez_core resolves `account_ids[i]` with `signing_requirements[i]` (Public or PublicNoSign) and
/// mentions it under `actor_state_program_account_ids_hex[i]`. The signing flag alone does not
/// make an account sign: LEZ v0.4.1's wallet also needs the mention's own `authorizes` flag, which
/// lez_core 0.8.1 (55c5bda9) leaves false; logos-execution-zone-module PR #90 (c4a403de) sets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LezArgs {
    pub account_ids: Vec<String>,
    pub root_mention: u64,
    pub signing_requirements: Vec<bool>,
    pub message: Vec<u8>,
    pub payer_account_id_hex: String,
    pub actor_state_program_account_ids_hex: Vec<String>,
    pub fee_params_json: String,
    pub dry_run: bool,
}

impl LezArgs {
    /// The same call by hand: `logosctl call lez_core send_generic_public_transaction …`, one
    /// shell line. Lists and the message go in logosctl's `json:` form (the message as the
    /// SDK's `{"_bytes": base64url}`, as the module sends it), the payer and the fee parameters
    /// as `str:`, so no hex is ever read as a number.
    pub fn logosctl(&self) -> String {
        // one shell word each, single-quoted (a quote inside closes, escapes and reopens)
        let word = |a: String| format!("'{}'", a.replace('\'', "'\\''"));
        let args = [
            format!("json:{}", serde_json::Value::from(self.account_ids.clone())),
            self.root_mention.to_string(),
            format!("json:{}", serde_json::Value::from(self.signing_requirements.clone())),
            format!("json:{}", logos_rust_sdk::bytes::encode(&self.message)),
            format!("str:{}", self.payer_account_id_hex),
            format!("json:{}", serde_json::Value::from(self.actor_state_program_account_ids_hex.clone())),
            format!("str:{}", self.fee_params_json),
            self.dry_run.to_string(),
        ];
        let words: Vec<String> = args.into_iter().map(word).collect();
        format!("logosctl call lez_core send_generic_public_transaction {}", words.join(" "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub account: [u8; 32],
    pub signs: bool,
    pub program: [u8; 32],
}

impl PublicTx {
    pub fn account_ids_hex(&self) -> Vec<String> {
        self.accounts.iter().map(|m| codec::hex(&m.account)).collect()
    }
    pub fn signing(&self) -> Vec<bool> {
        self.accounts.iter().map(|m| m.signs).collect()
    }
    pub fn programs_hex(&self) -> Vec<String> {
        self.accounts.iter().map(|m| codec::hex(&m.program)).collect()
    }
    /// What lez_core is called with for this transaction.
    pub fn lez_args(&self, dry_run: bool) -> LezArgs {
        LezArgs {
            account_ids: self.account_ids_hex(),
            root_mention: self.root_mention,
            signing_requirements: self.signing(),
            message: self.message.clone(),
            payer_account_id_hex: self.payer_hex.clone(),
            actor_state_program_account_ids_hex: self.programs_hex(),
            fee_params_json: self.fee_params_json.clone(),
            dry_run,
        }
    }
}

/// A public account as `get_account_public` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub nonce: u128,
    pub states: Vec<([u8; 32], Vec<u8>)>,
}

impl Account {
    /// The actor state `program` holds in this account (`Some(empty)` for an emptied one, as a
    /// closed job is).
    pub fn state(&self, program: &[u8; 32]) -> Option<&[u8]> {
        self.states.iter().find(|(p, _)| p == program).map(|(_, d)| d.as_slice())
    }

    /// The native balance: the `00…00` entry, u128 little-endian (no entry: 0).
    pub fn balance(&self) -> Result<u128, String> {
        match self.state(&NATIVE) {
            None | Some([]) => Ok(0),
            Some(d) if d.len() == 16 => Ok(u128::from_le_bytes(d.try_into().unwrap_or([0; 16]))),
            Some(d) => Err(format!("the native balance entry has {} bytes, not 16", d.len())),
        }
    }
}

pub const EMPTY: &str = "lez_core answered nothing (no wallet open in lez_core, a sequencer error, or an account the sequencer does not hold)";

fn hex32(s: &str, what: &str) -> Result<[u8; 32], String> {
    let b = codec::unhex(s.trim().trim_start_matches("0x")).map_err(|e| format!("{what}: {e}"))?;
    b.try_into().map_err(|_| format!("{what}: not 32 bytes"))
}

/// Parses a `get_account_public` answer. Empty is an error ([`EMPTY`]).
pub fn parse_account(reply: &str) -> Result<Account, String> {
    if reply.trim().is_empty() {
        return Err(EMPTY.into());
    }
    let mut v: serde_json::Value = serde_json::from_str(reply).map_err(|e| format!("get_account_public: not JSON ({e})"))?;
    if let Some(s) = v.as_str() {
        // a host that serialised the `tstr` once more
        v = serde_json::from_str(s).map_err(|e| format!("get_account_public: not JSON ({e})"))?;
    }
    let nonce = match &v["nonce"] {
        serde_json::Value::String(s) => s.parse::<u128>().map_err(|_| "get_account_public: nonce is not a number")?,
        serde_json::Value::Number(n) => u128::from(n.as_u64().ok_or("get_account_public: nonce is not a number")?),
        _ => return Err("get_account_public: no nonce".into()),
    };
    let list = v["actor_states"].as_array().ok_or("get_account_public: no actor_states list")?;
    let mut states = Vec::with_capacity(list.len());
    for s in list {
        let program = hex32(s["program"].as_str().ok_or("get_account_public: an actor state without a program")?, "actor state program")?;
        let data = match s["data"].as_str() {
            Some(d) => codec::unhex(d.trim_start_matches("0x")).map_err(|e| format!("actor state data: {e}"))?,
            None if s["data"].is_null() => Vec::new(),
            None => return Err("get_account_public: actor state data is not hex text".into()),
        };
        states.push((program, data));
    }
    Ok(Account { nonce, states })
}

/// Parses `get_balance` (decimal text). Empty is an error.
pub fn parse_balance(reply: &str) -> Result<u128, String> {
    let t = reply.trim().trim_matches('"');
    if t.is_empty() {
        return Err(EMPTY.into());
    }
    t.parse::<u128>().map_err(|_| format!("get_balance: not a number: {}", t.chars().take(40).collect::<String>()))
}

/// The engine's `Chain`, over `lez_core`.
pub struct LezChain<L: LezCore> {
    pub lez: std::sync::Arc<L>,
    pub program: [u8; 32],
    pub instance: [u8; 32],
}

impl<L: LezCore> LezChain<L> {
    fn read(&self, account: &[u8; 32]) -> Result<Result<Account, String>, Fail> {
        let r = self.lez.get_account_public(&codec::hex(account)).map_err(|e| Fail::new(format!("lez_core get_account_public: {e}")))?;
        Ok(parse_account(&r))
    }

    fn critical(&self, account: &[u8; 32]) -> bool {
        *account == codec::config_address(&self.program, &self.instance) || *account == codec::store_address(&self.program, &self.instance)
    }

    /// The operator's balance through `get_balance` (the cross-check of [`Account::balance`]).
    pub fn balance_by_get_balance(&self, account: &[u8; 32]) -> Result<u128, Fail> {
        let r = self.lez.get_balance(&codec::hex(account), BALANCE_IS_PUBLIC).map_err(|e| Fail::new(format!("lez_core get_balance: {e}")))?;
        parse_balance(&r).map_err(Fail::new)
    }

    /// An account's whole state (the submitter's reads: config, store, job), with the same rule
    /// for an empty answer as [`Chain::state`].
    pub fn account(&self, account: &[u8; 32]) -> Result<Option<Account>, Fail> {
        match self.read(account)? {
            Ok(a) => Ok(Some(a)),
            Err(e) if self.critical(account) => Err(Fail::new(format!("{e}: reading {}", codec::b58(account)))),
            Err(e) => {
                // The positive control: the instance's config PDA reads, so a wallet is open and the
                // sequencer answers; an empty answer for this account is then "not held".
                let config = codec::config_address(&self.program, &self.instance);
                match self.read(&config)? {
                    Ok(c) if c.state(&self.program).is_some_and(|d| !d.is_empty()) => Ok(None),
                    _ => Err(Fail::new(format!("{e}: reading {} (and the instance config did not read either)", codec::b58(account)))),
                }
            }
        }
    }
}

impl<L: LezCore> Chain for LezChain<L> {
    fn state(&self, account: &[u8; 32], program: &[u8; 32]) -> Result<Option<Vec<u8>>, Fail> {
        Ok(self.account(account)?.and_then(|a| a.state(program).map(<[u8]>::to_vec)))
    }
    fn balance(&self, account: &[u8; 32]) -> Result<u128, Fail> {
        match self.read(account)? {
            Ok(a) => a.balance().map_err(Fail::new),
            Err(e) => Err(Fail::new(format!("{e}: reading the operator {}", codec::b58(account)))),
        }
    }
}

#[cfg(test)]
pub mod stand_in {
    //! A chain in memory behind the `LezCore` calls, answering as lez_core does (empty text for an
    //! account it does not hold, or for everything while "no wallet" is set).
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// What the program does to the accounts when a transaction is included.
    pub type OnInclude = Box<dyn FnMut(&mut HashMap<[u8; 32], Account>) + Send>;

    #[derive(Default)]
    pub struct Lez {
        pub accounts: Mutex<HashMap<[u8; 32], Account>>,
        pub no_wallet: Mutex<bool>,
        pub height: Mutex<i64>,
        /// Every send: (tx, dry_run).
        pub sent: Mutex<Vec<(PublicTx, bool)>>,
        /// Every send as the arguments lez_core gets.
        pub args: Mutex<Vec<LezArgs>>,
        /// What each send answers: dry run, then real.
        pub dry_answer: Mutex<String>,
        pub real_answer: Mutex<String>,
        /// Applied to the accounts when a real send is polled as included.
        pub on_include: Mutex<Option<OnInclude>>,
        pub included: Mutex<bool>,
        pub opened: Mutex<Vec<(String, String, String)>>,
        /// `open` fails with an error that repeats its arguments (a careless host).
        pub open_echo: Mutex<bool>,
        /// Blocks the chain moves on at each height read (0: it stands still).
        pub height_step: Mutex<i64>,
        /// What `list_accounts` answers (None: every account it holds, as public).
        pub wallet_accounts: Mutex<Option<serde_json::Value>>,
    }

    impl Lez {
        pub fn put(&self, id: [u8; 32], program: [u8; 32], data: Vec<u8>) {
            let mut a = self.accounts.lock().unwrap();
            let e = a.entry(id).or_insert(Account { nonce: 0, states: Vec::new() });
            e.states.retain(|(p, _)| *p != program);
            e.states.push((program, data));
        }
        fn json(a: &Account) -> String {
            let states: Vec<_> = a.states.iter().map(|(p, d)| serde_json::json!({"program": codec::hex(p), "data": codec::hex(d)})).collect();
            serde_json::json!({"nonce": a.nonce.to_string(), "actor_states": states}).to_string()
        }
    }

    impl LezCore for Lez {
        fn get_account_public(&self, id_hex: &str) -> Result<String, String> {
            if *self.no_wallet.lock().unwrap() {
                return Ok(String::new());
            }
            let id = hex32(id_hex, "id").map_err(|e| e.to_string())?;
            Ok(self.accounts.lock().unwrap().get(&id).map(Self::json).unwrap_or_default())
        }
        fn get_balance(&self, id_hex: &str, is_public: bool) -> Result<String, String> {
            assert!(is_public);
            if *self.no_wallet.lock().unwrap() {
                return Ok(String::new());
            }
            let id = hex32(id_hex, "id").map_err(|e| e.to_string())?;
            Ok(self.accounts.lock().unwrap().get(&id).map_or(Ok(0), Account::balance)?.to_string())
        }
        fn current_block_height(&self) -> Result<i64, String> {
            if *self.no_wallet.lock().unwrap() {
                return Ok(0);
            }
            let mut h = self.height.lock().unwrap();
            *h += *self.height_step.lock().unwrap();
            Ok(*h)
        }
        fn open(&self, c: &str, s: &str, p: &str) -> Result<i64, String> {
            self.opened.lock().unwrap().push((c.into(), s.into(), p.into()));
            if *self.open_echo.lock().unwrap() {
                return Err(format!("wallet FFI error 3: open({c}, {s}, {p}) failed"));
            }
            *self.no_wallet.lock().unwrap() = false;
            Ok(0)
        }
        fn send_generic_public_transaction(&self, tx: &PublicTx, dry_run: bool) -> Result<String, String> {
            self.sent.lock().unwrap().push((tx.clone(), dry_run));
            self.args.lock().unwrap().push(tx.lez_args(dry_run));
            Ok(if dry_run { self.dry_answer.lock().unwrap().clone() } else { self.real_answer.lock().unwrap().clone() })
        }
        fn poll_transaction_status(&self, _tx: &str) -> Result<bool, String> {
            if !*self.included.lock().unwrap() {
                return Ok(false);
            }
            if let Some(f) = self.on_include.lock().unwrap().as_mut() {
                f(&mut self.accounts.lock().unwrap());
            }
            *self.height.lock().unwrap() += 1;
            Ok(true)
        }
        fn list_accounts(&self) -> Result<serde_json::Value, String> {
            if *self.no_wallet.lock().unwrap() {
                return Ok(serde_json::json!([]));
            }
            if let Some(v) = self.wallet_accounts.lock().unwrap().clone() {
                return Ok(v);
            }
            let ids: Vec<_> = self.accounts.lock().unwrap().keys().map(|id| serde_json::json!({"account_id": codec::hex(id), "is_public": true})).collect();
            Ok(serde_json::Value::Array(ids))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::Lez;
    use super::*;
    use std::sync::Arc;

    const REPLY: &str = r#"{"nonce":"3","actor_states":[{"program":"0000000000000000000000000000000000000000000000000000000000000000","data":"38019300000000000000000000000000"},{"program":"7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b","data":"0102"}]}"#;

    #[test]
    fn the_wallets_public_accounts_from_list_accounts() {
        let a = [0x11u8; 32];
        let b = [0x22u8; 32];
        let list = serde_json::json!([
            {"account_id": codec::hex(&a), "is_public": true},
            {"account_id": format!("0x{}", codec::hex(&b)), "is_public": true},
            {"account_id": codec::hex(&[0x33; 32]), "is_public": false},
        ]);
        assert_eq!(parse_account_list(&list).unwrap(), vec![a, b], "public ones only");
        // the host may hand the list over as JSON text
        assert_eq!(parse_account_list(&serde_json::Value::from(list.to_string())).unwrap(), vec![a, b]);
        assert!(parse_account_list(&serde_json::json!([])).unwrap().is_empty());
        for bad in [serde_json::json!({"a": 1}), serde_json::json!([{"is_public": true}]), serde_json::json!([{"account_id": "00"}]), serde_json::json!([{"account_id": "zz", "is_public": true}]), serde_json::Value::from("[")] {
            assert!(parse_account_list(&bad).unwrap_err().starts_with("lez_core list_accounts"), "{bad}");
        }
        assert_eq!(lez_failure("open", "wallet FFI error 3"), "lez_core open failed: wallet FFI error 3; lez_core's own log line (in the daemon's log) has the reason");
        assert_eq!(lez_failure("open", "timed out"), "lez_core open failed: timed out");
    }

    #[test]
    fn state_and_balance_from_a_get_account_public_reply() {
        let a = parse_account(REPLY).unwrap();
        assert_eq!(a.nonce, 3);
        assert_eq!(a.balance().unwrap(), 0x0093_0138); // 9_634_104
        assert_eq!(a.state(&[0x7b; 32]), Some(&[1u8, 2][..]));
        // a program the account holds no state for
        assert_eq!(a.state(&[0x11; 32]), None);
        // a host that encoded the text once more
        assert_eq!(parse_account(&serde_json::to_string(REPLY).unwrap()).unwrap(), a);
        // an emptied entry (a closed job) is Some(empty), which job_state reads as absent
        let closed = parse_account(r#"{"nonce":"0","actor_states":[{"program":"7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b7b","data":""}]}"#).unwrap();
        assert_eq!(closed.state(&[0x7b; 32]), Some(&[][..]));
        assert_eq!(lc_follower::codec::job_state(closed.state(&[0x7b; 32]), b"x"), lc_follower::codec::Job::Absent);
        assert_eq!(closed.balance().unwrap(), 0);
    }

    #[test]
    fn an_empty_reply_is_an_error_not_no_state() {
        assert_eq!(parse_account("").unwrap_err(), EMPTY);
        assert_eq!(parse_account("  ").unwrap_err(), EMPTY);
        assert!(parse_account("{}").is_err());
        assert!(parse_account(r#"{"nonce":"1","actor_states":[{"program":"00","data":""}]}"#).is_err());
        assert_eq!(parse_balance("").unwrap_err(), EMPTY);
        assert_eq!(parse_balance("1234").unwrap(), 1234);
        assert!(parse_balance("x").is_err());
    }

    fn chain(lez: Arc<Lez>) -> LezChain<Lez> {
        LezChain { lez, program: [0x7b; 32], instance: [9; 32] }
    }

    #[test]
    fn the_engine_chain_reads_absent_only_after_a_positive_control() {
        let lez = Arc::new(Lez::default());
        let c = chain(lez.clone());
        let config = codec::config_address(&[0x7b; 32], &[9; 32]);
        let store = codec::store_address(&[0x7b; 32], &[9; 32]);
        let job = [5u8; 32];
        // nothing readable at all: every read is an error, including the job's
        assert!(c.state(&config, &[0x7b; 32]).is_err());
        assert!(c.state(&store, &[0x7b; 32]).is_err());
        assert!(c.state(&job, &[0x7b; 32]).unwrap_err().what.contains("did not read either"));
        lez.put(config, [0x7b; 32], vec![1, 2, 3]);
        lez.put(store, [0x7b; 32], vec![4]);
        // the config reads: a job PDA lez_core does not hold is absent
        assert_eq!(c.state(&job, &[0x7b; 32]).unwrap(), None);
        assert_eq!(c.state(&config, &[0x7b; 32]).unwrap(), Some(vec![1, 2, 3]));
        // the store missing is never "absent"
        lez.accounts.lock().unwrap().remove(&store);
        assert!(c.state(&store, &[0x7b; 32]).is_err());
        // no wallet open: errors again, never absent and never balance 0
        *lez.no_wallet.lock().unwrap() = true;
        assert!(c.state(&job, &[0x7b; 32]).is_err());
        assert!(c.balance(&[3; 32]).is_err());
        assert!(c.balance_by_get_balance(&[3; 32]).is_err());
    }

    #[test]
    fn the_balance_matches_get_balance() {
        let lez = Arc::new(Lez::default());
        let c = chain(lez.clone());
        lez.put([3; 32], NATIVE, 400_000_123u128.to_le_bytes().to_vec());
        assert_eq!(c.balance(&[3; 32]).unwrap(), 400_000_123);
        assert_eq!(c.balance_by_get_balance(&[3; 32]).unwrap(), 400_000_123);
        lez.put([3; 32], NATIVE, vec![1, 2, 3]);
        assert!(c.balance(&[3; 32]).is_err());
    }
}
