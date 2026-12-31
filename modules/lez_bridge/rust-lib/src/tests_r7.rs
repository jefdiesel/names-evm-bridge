// SPDX-License-Identifier: MIT OR Apache-2.0
//! RFP-022 R7 ("Interrupted user operation is harmless") test suite:
//! - Unreadable persistent stores (`positions.json`, `wallet.json`, `config.json`, `bridges.json`,
//!   and `jobs/<id>.json`): truncated JSON, non-object JSON, and mode 000 files refuse every write,
//!   report plain errors on listing reads instead of empty lists, and keep a single mode-0600 copy
//!   beside the file when readable.
//! - Restart tests for every user operation in order (plan/make deposit, claim deposit, relayed
//!   claim, redeem/burn on LEZ, exits and release on Ethereum, recovery, Ethereum and LEZ admin).

use super::*;
use std::os::unix::fs::PermissionsExt;

fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("bad json ({e}): {s}"))
}

fn err(s: &str) -> String {
    let v = parse(s);
    assert_eq!(v["success"], false, "expected failure, got {v}");
    v["error"].as_str().expect("error string").to_owned()
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "lez-bridge-r7-{tag}-{}-{:x}",
        std::process::id(),
        u64::from_le_bytes(util::random32().unwrap()[..8].try_into().unwrap())
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn new_bridge(data: PathBuf) -> Bridge {
    let cfg = Config::load(&data);
    let mut b = Bridge {
        data,
        cfg,
        fixtures: None,
        registry_cache: None,
        eth_override: None,
        relayed: Default::default(),
    };
    b.relayed.deposit_guard_off = true; // these bridges are closed today; the gate has its own tests (tests_v8.rs)
    b.runner().adopt();
    b
}

fn unreadable_backups(dir: &Path, stem: &str) -> Vec<PathBuf> {
    let prefix = format!("{stem}.unreadable-");
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".json"))
        })
        .collect();
    out.sort();
    out
}

fn assert_plain_unreadable_error(msg: &str, path: &Path) {
    assert!(
        msg.contains("Nothing was changed"),
        "error must say nothing was changed: {msg}"
    );
    assert!(
        msg.contains(&path.display().to_string()),
        "error must name the file {}: {msg}",
        path.display()
    );
}

// ── Unreadable store tests (positions.json + other protected persistent files) ──

#[test]
fn r7_unreadable_positions_truncated_refuses_writes_and_copies_once() {
    let dir = temp_dir("pos-trunc");
    let pos_path = dir.join("positions.json");
    let corrupt = b"{\"deposits\":[{\"id\":\"dep-deadbeef0001\",\"secret\":\"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"";
    util::write_private(&pos_path, corrupt).unwrap();

    let mut b = new_bridge(dir.clone());

    // Every listing read reports the error instead of "no deposits".
    let e_dep = err(&b.deposits());
    assert_plain_unreadable_error(&e_dep, &pos_path);
    let e_rec = err(&b.receives());
    assert_plain_unreadable_error(&e_rec, &pos_path);
    let e_ex = err(&b.exits());
    assert_plain_unreadable_error(&e_ex, &pos_path);
    let e_sb = err(&b.send_backs());
    assert_plain_unreadable_error(&e_sb, &pos_path);

    // Every write is refused and leaves positions.json byte-for-byte untouched.
    let e_put = b.store().put_deposit(json!({ "id": "dep-new", "secret": "0x11" })).unwrap_err();
    assert_plain_unreadable_error(&e_put, &pos_path);
    let e_rdm = b.store().put_redeem(json!({ "id": "rdm-new" })).unwrap_err();
    assert_plain_unreadable_error(&e_rdm, &pos_path);
    let e_save = b.store().save(&json!({ "deposits": [], "redeems": [] })).unwrap_err();
    assert_plain_unreadable_error(&e_save, &pos_path);

    assert_eq!(std::fs::read(&pos_path).unwrap(), corrupt, "positions.json must not be overwritten");

    // Copy was made once beside positions.json with mode 0600 and identical contents.
    let backups = unreadable_backups(&dir, "positions");
    assert_eq!(backups.len(), 1, "expected exactly 1 backup copy, got {backups:?}");
    assert_eq!(std::fs::read(&backups[0]).unwrap(), corrupt);
    assert_eq!(std::fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777, 0o600);

    // Restarting the module and hitting the error again still leaves exactly one backup copy.
    drop(b);
    let mut b2 = new_bridge(dir.clone());
    assert_plain_unreadable_error(&err(&b2.deposits()), &pos_path);
    assert!(b2.store().put_deposit(json!({ "id": "dep-new2" })).is_err());
    assert_eq!(unreadable_backups(&dir, "positions").len(), 1, "backup must only be copied once across restarts");
    assert_eq!(std::fs::read(&pos_path).unwrap(), corrupt);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_unreadable_positions_non_object_json_refuses_writes_and_copies_once() {
    let dir = temp_dir("pos-nonobj");
    let pos_path = dir.join("positions.json");
    let non_obj = b"[{\"id\":\"dep-1\",\"secret\":\"0xbb\"}]";
    util::write_private(&pos_path, non_obj).unwrap();

    let mut b = new_bridge(dir.clone());

    assert_plain_unreadable_error(&err(&b.deposits()), &pos_path);
    assert_plain_unreadable_error(&err(&b.receives()), &pos_path);
    assert_plain_unreadable_error(&err(&b.exits()), &pos_path);
    assert_plain_unreadable_error(&err(&b.send_backs()), &pos_path);

    let e_put = b.store().put_deposit(json!({ "id": "dep-new" })).unwrap_err();
    assert_plain_unreadable_error(&e_put, &pos_path);
    let e_rdm = b.store().put_redeem(json!({ "id": "rdm-new" })).unwrap_err();
    assert_plain_unreadable_error(&e_rdm, &pos_path);

    assert_eq!(std::fs::read(&pos_path).unwrap(), non_obj, "positions.json must stay untouched");

    let backups = unreadable_backups(&dir, "positions");
    assert_eq!(backups.len(), 1, "expected exactly 1 backup copy, got {backups:?}");
    assert_eq!(std::fs::read(&backups[0]).unwrap(), non_obj);
    assert_eq!(std::fs::metadata(&backups[0]).unwrap().permissions().mode() & 0o777, 0o600);

    // Repeat write still keeps 1 backup.
    assert!(b.store().put_deposit(json!({ "id": "dep-another" })).is_err());
    assert_eq!(unreadable_backups(&dir, "positions").len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_unreadable_positions_mode_000_refuses_writes_and_leaves_file_untouched() {
    let dir = temp_dir("pos-mode000");
    let pos_path = dir.join("positions.json");
    let original = br#"{"deposits":[{"id":"dep-secret","secret":"0x1234"}],"redeems":[]}"#;
    util::write_private(&pos_path, original).unwrap();
    std::fs::set_permissions(&pos_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    // Guard against running tests as root (where chmod 000 is still readable by the OS).
    let os_blocks_read = std::fs::read(&pos_path).is_err();
    if os_blocks_read {
        let mut b = new_bridge(dir.clone());

        let e_dep = err(&b.deposits());
        assert_plain_unreadable_error(&e_dep, &pos_path);
        assert_plain_unreadable_error(&err(&b.receives()), &pos_path);
        assert_plain_unreadable_error(&err(&b.exits()), &pos_path);
        assert_plain_unreadable_error(&err(&b.send_backs()), &pos_path);

        let e_put = b.store().put_deposit(json!({ "id": "dep-new" })).unwrap_err();
        assert_plain_unreadable_error(&e_put, &pos_path);
        let e_rdm = b.store().put_redeem(json!({ "id": "rdm-new" })).unwrap_err();
        assert_plain_unreadable_error(&e_rdm, &pos_path);
        let e_save = b.store().save(&json!({ "deposits": [], "redeems": [] })).unwrap_err();
        assert_plain_unreadable_error(&e_save, &pos_path);

        // No empty/partial backup file was created when the OS refused reading the file.
        assert_eq!(unreadable_backups(&dir, "positions").len(), 0);
        // Mode is still 000 and contents are intact once permissions are restored.
        assert_eq!(std::fs::metadata(&pos_path).unwrap().permissions().mode() & 0o777, 0o000);
    }

    std::fs::set_permissions(&pos_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read(&pos_path).unwrap(), original, "original secret file must be intact");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_unreadable_wallet_config_bridges_and_job_files_are_protected() {
    let dir = temp_dir("other-stores");

    // 1. wallet.json (truncated)
    let wallet_path = dir.join("wallet.json");
    let bad_wallet = b"{\"jobs\":[{\"id\":\"wr-1\"";
    util::write_private(&wallet_path, bad_wallet).unwrap();
    let mut b = new_bridge(dir.clone());
    assert_plain_unreadable_error(&err(&b.relayed_claims()), &wallet_path);
    assert_plain_unreadable_error(&err(&b.jobs()), &wallet_path);
    assert_plain_unreadable_error(&b.put_wstate(&json!({})).unwrap_err(), &wallet_path);
    assert_eq!(std::fs::read(&wallet_path).unwrap(), bad_wallet);
    let w_backups = unreadable_backups(&dir, "wallet");
    assert_eq!(w_backups.len(), 1);
    assert_eq!(std::fs::metadata(&w_backups[0]).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read(&w_backups[0]).unwrap(), bad_wallet);
    let _ = std::fs::remove_file(&wallet_path);

    // 2. config.json (non-object JSON)
    let cfg_path = dir.join("config.json");
    let bad_cfg = b"\"not-an-object\"";
    util::write_private(&cfg_path, bad_cfg).unwrap();
    let mut b = new_bridge(dir.clone());
    assert_plain_unreadable_error(&err(&b.config()), &cfg_path);
    assert_plain_unreadable_error(
        &err(&b.set_eth_rpc("11155111".into(), "https://sepolia.gateway.tenderly.co".into())),
        &cfg_path,
    );
    assert_eq!(std::fs::read(&cfg_path).unwrap(), bad_cfg);
    let c_backups = unreadable_backups(&dir, "config");
    assert_eq!(c_backups.len(), 1);
    assert_eq!(std::fs::metadata(&c_backups[0]).unwrap().permissions().mode() & 0o777, 0o600);
    let _ = std::fs::remove_file(&cfg_path);

    // 3. bridges.json (truncated)
    let bridges_path = dir.join("bridges.json");
    let bad_bridges = b"{\"added\":[";
    util::write_private(&bridges_path, bad_bridges).unwrap();
    let mut b = new_bridge(dir.clone());
    assert_plain_unreadable_error(&err(&b.bridges()), &bridges_path);
    assert_plain_unreadable_error(&err(&b.send_back_recipients("".into())), &bridges_path);
    assert_plain_unreadable_error(
        &b.remember_recipient("Public/acct", 11_155_111, &[0x11; 20]).unwrap_err(),
        &bridges_path,
    );
    assert_eq!(std::fs::read(&bridges_path).unwrap(), bad_bridges);
    let br_backups = unreadable_backups(&dir, "bridges");
    assert_eq!(br_backups.len(), 1);
    assert_eq!(std::fs::metadata(&br_backups[0]).unwrap().permissions().mode() & 0o777, 0o600);

    // 4. jobs/<id>.json (truncated): job(id) reports unreadable instead of "there is no job", and file is untouched.
    let job_dir = jobs::jobs_dir(&dir);
    let job_path = job_dir.join("claim-123.json");
    let bad_job = b"{\"id\":\"claim-123\",\"state\":";
    util::write_private(&job_path, bad_job).unwrap();
    assert_plain_unreadable_error(&err(&b.job("claim-123".into())), &job_path);
    assert_eq!(std::fs::read(&job_path).unwrap(), bad_job);
    assert_eq!(unreadable_backups(&job_dir, "claim-123").len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Shared stand-in fixtures for R7 restart tests ──────────────────────────

use crate::eth::{word_address, word_u64};
use crate::lez::{LezRpc, Problem};
use crate::util::{sha256, to_hex};
use crate::wallet::stand_in;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const V8_FIXTURE: &str = include_str!("../testdata/deployment-v8-fixture.json");
const R7_CHANNEL: &str = "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374";
const R7_PAYER: &str = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT";

fn ok(s: &str) -> Value {
    let v = parse(s);
    assert_eq!(v["success"], true, "expected success, got {v}");
    v["value"].clone()
}

fn r7_bytes_json(b: &[u8]) -> Value {
    Value::from(b.iter().map(|x| json!(x)).collect::<Vec<_>>())
}

fn r7_app_secret_val(scope: &str, ctx_hex: &str, tag: &str, index: u64) -> [u8; 32] {
    sha256(&[b"r7-test-seed", scope.as_bytes(), ctx_hex.as_bytes(), tag.as_bytes(), &index.to_le_bytes()])
}

fn setup_r7_app_secret() {
    stand_in::handle("app_secret", |args| {
        let scope = args[1].as_str().unwrap();
        let ctx = args[2].as_str().unwrap();
        let tag = args[3].as_str().unwrap();
        let first = args[4].as_u64().unwrap();
        let count = args[5].as_u64().unwrap();
        let values: Vec<String> = (0..count).map(|o| hex0x(&r7_app_secret_val(scope, ctx, tag, first + o))).collect();
        stand_in::ok(json!({ "granted": true, "first": first, "values": values }))
    });
}

fn encode_deposit_log(vault: &[u8; 20], token: &[u8; 20], denom_index: u32, commitment: &[u8; 32], leaf_index: u64, root: &[u8; 32], block: u64) -> Value {
    let mut data = Vec::with_capacity(4 * 32);
    data.extend_from_slice(&word_u64(u64::from(denom_index)));
    data.extend_from_slice(commitment);
    data.extend_from_slice(&word_u64(leaf_index));
    data.extend_from_slice(root);
    json!({
        "address": eth::addr_hex(vault),
        "blockNumber": format!("0x{block:x}"),
        "transactionHash": format!("0x{:064x}", leaf_index + 500),
        "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(token))],
        "data": hex0x(&data),
    })
}

fn encode_vault_token_config(decimals: u64, denoms: &[u128]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&word_u64(1)); // registered
    out.extend_from_slice(&word_u64(0)); // deposits_frozen
    out.extend_from_slice(&word_u64(0)); // releases_frozen
    out.extend_from_slice(&word_u64(decimals));
    out.extend_from_slice(&word_u64(0)); // release_delay_s
    let off_d = 9 * 32u64;
    let off_df = off_d + (1 + denoms.len() as u64) * 32;
    let off_wf = off_df + (1 + denoms.len() as u64) * 32;
    out.extend_from_slice(&word_u64(off_d));
    out.extend_from_slice(&word_u64(off_df));
    out.extend_from_slice(&word_u64(off_wf));
    out.extend_from_slice(&word_u64(0)); // accrued_fees
    out.extend_from_slice(&word_u64(denoms.len() as u64));
    for d in denoms {
        out.extend_from_slice(&wallet::u256(*d));
    }
    out.extend_from_slice(&word_u64(denoms.len() as u64));
    for _ in denoms {
        out.extend_from_slice(&word_u64(0));
    }
    out.extend_from_slice(&word_u64(denoms.len() as u64));
    for _ in denoms {
        out.extend_from_slice(&word_u64(0));
    }
    out
}

#[derive(Default)]
struct R7EthState {
    chain_id: u64,
    vault: [u8; 20],
    cfg_id: [u8; 32],
    latest: u64,
    finalized: u64,
    deposit_logs: Vec<Value>,
    header_json: Option<Value>,
    proof_json: Option<Value>,
    token_decimals: u64,
    token_denoms: Vec<u128>,
    exit_count: u64,
    exit_root: [u8; 32],
    update_logs: Vec<Value>,
    releasable_at: u64,
    release_nullifiers_spent: HashMap<[u8; 32], bool>,
    released_logs: Vec<Value>,
    release_image_id: [u8; 32],
    verifier_addr: [u8; 20],
    eth_burns: u64,
}

#[derive(Clone)]
struct R7Eth(Arc<Mutex<R7EthState>>);

impl eth::EthSource for R7Eth {
    fn describe(&self) -> String {
        "r7-eth".into()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let s = self.0.lock().unwrap();
        let sel = &data[..4];
        if sel == util::selector("depositCount()") {
            return Ok(word_u64(s.deposit_logs.len() as u64).to_vec());
        }
        if sel == util::selector("depositRoot()") {
            return Ok(s.deposit_logs.last().map_or([0u8; 32], |l| {
                let raw = util::hex_bytes(l["data"].as_str().unwrap()).unwrap();
                raw[96..128].try_into().unwrap()
            }).to_vec());
        }
        if sel == util::selector("exitCount()") {
            return Ok(word_u64(s.exit_count).to_vec());
        }
        if sel == util::selector("exitRoot()") {
            return Ok(s.exit_root.to_vec());
        }
        if sel == util::selector("cfgId()") {
            return Ok(s.cfg_id.to_vec());
        }
        if sel == util::selector("depositsFrozen()")
            || sel == util::selector("releasesFrozen()")
            || sel == util::selector("globalDepositsFrozen()")
            || sel == util::selector("globalReleasesFrozen()")
            || sel == util::selector("reclaimsFrozen()")
        {
            return Ok(word_u64(0).to_vec());
        }
        if sel == util::selector("minReleaseDelay()") || sel == util::selector("adminDelay()") {
            return Ok(word_u64(0).to_vec());
        }
        if sel == util::selector("admin()") || sel == util::selector("freezer()") || sel == util::selector("feeRecipient()") || sel == util::selector("pendingAdmin()") {
            return Ok(word_address(&[0x11; 20]).to_vec());
        }
        if sel == util::selector("verifier()") {
            return Ok(word_address(&s.verifier_addr).to_vec());
        }
        if sel == util::selector("updateImageId()") {
            return Ok([0x22; 32].to_vec());
        }
        if sel == util::selector("releaseImageId()") {
            return Ok(s.release_image_id.to_vec());
        }
        if sel == util::selector("tokenConfig(address)") {
            return Ok(encode_vault_token_config(s.token_decimals, &s.token_denoms));
        }
        if sel == util::selector("relayFeeMenu(address,uint32)") {
            let mut out = Vec::new();
            out.extend_from_slice(&word_u64(32));
            out.extend_from_slice(&word_u64(0));
            return Ok(out);
        }
        if sel == util::selector("counters(address,uint256)") {
            let mut out = Vec::new();
            out.extend_from_slice(&word_u64(s.deposit_logs.len() as u64));
            out.extend_from_slice(&word_u64(0));
            out.extend_from_slice(&word_u64(s.eth_burns));
            out.extend_from_slice(&word_u64(0));
            return Ok(out);
        }
        if sel == util::selector("tokenCapState(address)") || sel == util::selector("capState(address)") || sel == util::selector("globalCapState()") {
            return Ok(vec![0u8; 32 * 5]);
        }
        if sel == util::selector("releaseDelayState(address)") {
            return Ok(vec![0u8; 32 * 4]);
        }
        if sel == util::selector("capWeight(address)") {
            return Ok(word_u64(0).to_vec());
        }
        if sel == util::selector("releasableAt(address,bytes32)") {
            return Ok(word_u64(s.releasable_at).to_vec());
        }
        if sel == util::selector("releaseNullifierSpent(bytes32)") {
            let nf: [u8; 32] = data[4..36].try_into().unwrap();
            let spent = s.release_nullifiers_spent.get(&nf).copied().unwrap_or(false);
            return Ok(word_u64(u64::from(spent)).to_vec());
        }
        if sel == util::selector("verify(bytes,bytes32,bytes32)") && *to == s.verifier_addr {
            return Ok(Vec::new());
        }
        if sel == util::selector("quote(address,uint32)") {
            let mut out = Vec::new();
            let d = s.token_denoms.first().copied().unwrap_or(10_000_000_000_000_000);
            out.extend_from_slice(&wallet::u256(d));
            out.extend_from_slice(&word_u64(0));
            out.extend_from_slice(&word_u64(0));
            out.extend_from_slice(&wallet::u256(d));
            return Ok(out);
        }
        if sel == util::selector("feeBps()") {
            return Ok(word_u64(0).to_vec());
        }
        Err(format!("r7-eth: unhandled selector {}", to_hex(sel)))
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let s = self.0.lock().unwrap();
        let n = if tag == "finalized" {
            s.finalized
        } else if tag == "latest" {
            s.latest
        } else {
            u64::from_str_radix(tag.trim_start_matches("0x"), 16).unwrap_or(s.latest)
        };
        Ok(eth::BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: 1_750_000_000 })
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        let s = self.0.lock().unwrap();
        if let Some(hdr) = &s.header_json {
            if hdr["hash"].as_str().is_some_and(|h| h.eq_ignore_ascii_case(hash)) {
                let n = u64::from_str_radix(hdr["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                return Ok(Some(eth::BlockInfo { number: n, hash: hash.to_owned(), timestamp: 1_750_000_000 }));
            }
        }
        Ok(None)
    }
    fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
        let s = self.0.lock().unwrap();
        if let Some(hdr) = &s.header_json {
            if hdr["hash"].as_str().is_some_and(|h| h.eq_ignore_ascii_case(hash)) {
                return Ok(Some(hdr.clone()));
            }
        }
        Ok(None)
    }
    fn get_proof(&self, _address: &[u8; 20], _keys: &[[u8; 32]], _block_number: u64) -> Result<Value, String> {
        self.0.lock().unwrap().proof_json.clone().ok_or_else(|| "no proof configured".to_owned())
    }
    fn logs(&self, _address: &[u8; 20], topic: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        let s = self.0.lock().unwrap();
        let src = if *topic == eth::deposit_topic() {
            &s.deposit_logs
        } else if *topic == sendback::update_topic() {
            &s.update_logs
        } else if *topic == sendback::released_topic() {
            &s.released_logs
        } else {
            return Ok(Vec::new());
        };
        Ok(src
            .iter()
            .filter(|l| {
                let b = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                b >= from && b <= to
            })
            .cloned()
            .collect())
    }
    fn code_len(&self, _address: &[u8; 20]) -> Result<usize, String> {
        Ok(0)
    }
    fn chain_id(&self) -> Result<u64, String> {
        Ok(self.0.lock().unwrap().chain_id)
    }
}

#[derive(Default)]
struct R7LezState {
    accounts: HashMap<String, Value>,
    tx_blocks: HashMap<String, u64>,
    nonces: HashMap<String, u64>,
    relay_claims: Vec<String>,
    relay_claim_replies: VecDeque<Result<Value, Problem>>,
    relay_burns: Vec<String>,
    relay_burn_replies: VecDeque<Result<Value, Problem>>,
    tip: u64,
    blocks: HashMap<u64, Vec<u8>>,
    relay_bridge: String,
    burns_enabled: bool,
    settle_available: bool,
    settle_calls: Vec<Value>,
    settle_status: Value,
    channel: String,
    asked: Vec<String>,
}

struct R7Lez(Mutex<R7LezState>);

impl LezRpc for R7Lez {
    fn describe(&self) -> String {
        "r7-lez".into()
    }
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        let mut s = self.0.lock().unwrap();
        s.asked.push(method.to_owned());
        match method {
            "getAccount" => {
                let id = params[0].as_str().unwrap();
                let ch = if s.channel.is_empty() { R7_CHANNEL } else { s.channel.as_str() };
                let (stake_pda, stake_val) = r7_sequencer_stake(&format!("0x{}", ch.trim_start_matches("0x")));
                if id == stake_pda {
                    return Ok(stake_val);
                }
                Ok(s.accounts.get(id).cloned().unwrap_or(Value::Null))
            }
            "getFeeState" => Ok(json!({ "base_fee_exec": 8, "base_fee_stor": 1 })),
            "getChannelId" => Ok(json!(if s.channel.is_empty() { R7_CHANNEL } else { s.channel.as_str() })),
            "getLastBlockId" => Ok(json!(s.tip)),
            "getTransaction" => Ok(match s.tx_blocks.get(params[0].as_str().unwrap()) {
                Some(b) => json!(["tx", b]),
                None => Value::Null,
            }),
            "getTransactionReceipt" => {
                let h = params[0].as_str().unwrap();
                if s.tx_blocks.contains_key(h) {
                    Ok(json!({ "success": true }))
                } else {
                    Ok(Value::Null)
                }
            }
            "getAccountsNonces" => {
                let n = &s.nonces;
                Ok(Value::from(
                    params[0]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|a| json!(n.get(a.as_str().unwrap()).copied().unwrap_or(0)))
                        .collect::<Vec<_>>(),
                ))
            }
            "getBlockRange" => {
                let (a, b) = (params[0].as_u64().unwrap(), params[1].as_u64().unwrap());
                Ok(Value::from((a..=b).map(|i| s.blocks.get(&i).map_or_else(|| r7_bytes_json(&[1, 2, 3]), |x| r7_bytes_json(x))).collect::<Vec<_>>()))
            }
            "bridge_relayInfo" => Ok(json!({
                "payer": R7_PAYER,
                "bridge": s.relay_bridge,
                "max_gas": 250000,
                "max_fee": "2500000",
                "burns": s.burns_enabled,
            })),
            "bridge_relayClaim" => {
                s.relay_claims.push(params[0].as_str().unwrap().to_owned());
                s.relay_claim_replies
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({ "ok": true, "tx_hash": "ab".repeat(32) })))
            }
            "bridge_relayBurn" => {
                s.relay_burns.push(params[0].as_str().unwrap().to_owned());
                s.relay_burn_replies
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({ "ok": true, "tx_hash": "cd".repeat(32) })))
            }
            "bridge_settleInfo" => Ok(crate::tests_sendback::payout_info(s.settle_available, &[0x33; 32])),
            "bridge_settle" => {
                s.settle_calls.push(params[0].clone());
                Ok(json!({ "ok": true, "id": "settle-r7-1", "stage": "queued" }))
            }
            "bridge_settleStatus" => Ok(s.settle_status.clone()),
            _ => Err(Problem::new("refused", format!("r7-lez: unhandled {method}"))),
        }
    }
}

fn encode_standin_config(d: &Deployment, lez_burns: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    b.extend(util::hex32(&format!("0x{R7_CHANNEL}")).unwrap());
    b.extend([0u8; 32]);
    b.extend(util::lez_account(&d.token_program).unwrap());
    b.extend([7u8; 32]); // admin
    b.push(0); // pending_admin
    b.extend([7u8; 32]); // freezer
    b.extend([7u8; 32]); // attestor
    b.extend([0u8, 0u8]); // mint_frozen, burn_frozen
    b.extend((d.tokens.len() as u32).to_le_bytes());
    for t in &d.tokens {
        b.extend(t.eth_token);
        b.extend(util::lez_account(&t.definition).unwrap());
        b.push(t.decimals);
        let denoms = if !t.denoms.is_empty() {
            t.denoms.clone()
        } else if t.eth_token == [0u8; 20] {
            vec![10u128.pow(16), 10u128.pow(17), 10u128.pow(18)]
        } else {
            vec![100_000_000, 1_000_000_000, 10_000_000_000]
        };
        b.extend((denoms.len() as u32).to_le_bytes());
        for dm in &denoms {
            b.extend(dm.to_le_bytes());
        }
        b.extend((denoms.len() as u32).to_le_bytes());
        for _ in &denoms {
            b.extend(0u64.to_le_bytes());
        }
        b.extend((denoms.len() as u32).to_le_bytes());
        for (idx, _) in denoms.iter().enumerate() {
            b.extend((if idx == 0 { lez_burns } else { 0u64 }).to_le_bytes());
        }
        b.extend([0u8; 32]); // claimed_value + burned_value
        b.extend([1u8, 0u8, 0u8]); // registered, mint_frozen, burn_frozen
    }
    b.push(0); // stand-in root source
    b.extend(25_000_000u128.to_le_bytes());
    b
}

fn encode_attested_config(d: &Deployment, sponsor_amount: u128) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    let ch = util::hex32(d.bridge["lez_chain_id"].as_str().unwrap()).unwrap();
    b.extend(ch);
    let zid = util::hex32(d.bridge["zone_id"].as_str().unwrap()).unwrap();
    b.extend(zid);
    b.extend(util::lez_account(&d.token_program).unwrap());
    b.extend([7u8; 32]); // admin
    b.push(0); // pending_admin
    b.extend([7u8; 32]); // freezer
    b.extend([7u8; 32]); // attestor
    b.extend([0u8, 0u8]);
    b.extend((d.tokens.len() as u32).to_le_bytes());
    for t in &d.tokens {
        b.extend(t.eth_token);
        b.extend(util::lez_account(&t.definition).unwrap());
        b.push(t.decimals);
        b.extend((t.denoms.len() as u32).to_le_bytes());
        for dm in &t.denoms {
            b.extend(dm.to_le_bytes());
        }
        for _ in 0..2 {
            b.extend((t.denoms.len() as u32).to_le_bytes());
            for _ in &t.denoms {
                b.extend(0u64.to_le_bytes());
            }
        }
        b.extend([0u8; 32]);
        b.extend([1u8, 0u8, 0u8]);
    }
    b.push(1); // RFP-021 attestation
    b.extend(util::lez_account(&d.attest_program).unwrap());
    b.extend(util::hex32(&d.attest_instance).unwrap());
    b.extend(83u64.to_le_bytes());
    b.extend(sponsor_amount.to_le_bytes());
    b
}

fn r7_actor_account(program: &str, bytes: &[u8]) -> Value {
    json!({ "data": { "actor_states": { program: bytes } } })
}

fn r7_config_account(program: &str, bytes: &[u8], float: u128) -> Value {
    json!({
        "data": {
            "actor_states": {
                program: bytes,
                lez::NATIVE: float.to_le_bytes().to_vec(),
            }
        }
    })
}

fn r7_sequencer_stake(channel_hex: &str) -> (String, Value) {
    let prog = lez::system_program_id(b"sequencer_stake");
    let prog_b58 = lez::b58(&prog);
    let pda = lez::b58(&lez::pda(&prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
    let ch = util::hex32(channel_hex).unwrap();
    let mut raw = vec![0u8, 1u8];
    raw.extend_from_slice(&ch);
    (pda, json!({ "data": { "actor_states": { prog_b58: raw } } }))
}

fn r7_holding(def: &str, v: u128) -> Vec<u8> {
    let mut b = vec![0u8];
    b.extend(1u32.to_le_bytes());
    b.extend(util::lez_account(def).unwrap());
    b.extend(v.to_le_bytes());
    b
}

fn attach_mocks(b: &mut Bridge, eth: &R7Eth, lez: &Arc<R7Lez>) {
    b.eth_override = Some(Box::new(eth.clone()));
    b.relayed.rpc_override = Some(lez.clone());
}

fn write_fake_cli(dir: &Path, acct: &str) -> (PathBuf, PathBuf) {
    let wallet_dir = dir.join("fake-cli-wallet");
    std::fs::create_dir_all(&wallet_dir).unwrap();
    std::fs::write(wallet_dir.join("storage.json"), "{}").unwrap();
    let cli = dir.join("fake-lez-bridge");
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--sequencer" ]; then shift 2; fi
if [ "$1" = "--help" ]; then echo "--json"; exit 0; fi
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  accounts)
    printf '{{"accounts":[{{"account":"{acct}","kind":"private","path":"m/0","label":null}}]}}\n'
    ;;
  commitment)
    echo "0x1111111111111111111111111111111111111111111111111111111111111111"
    ;;
  show)
    printf '{{"cfg_id":"0x7f1ab05e910781ef1c6bd7747b8221372377dc785bc09e303e687d2d4f284b11","admin":"{acct}","freezer":"{acct}","mint_frozen":false,"burn_frozen":false,"sponsor_amount":"20000000","float":"100000000","root_source":{{"kind":"stand_in"}},"tokens":[{{"eth_token":"0x0000000000000000000000000000000000000000","definition":"AuyvsTwpPsbfisc8DCHkhpWLwQg7iG13n4VNBsf3UAwJ","decimals":18,"denoms":["10000000000000000","100000000000000000","1000000000000000000"],"claims":[0,0,0],"burns":[0,0,0],"claimed_value":"0","burned_value":"0","registered":true,"mint_frozen":false,"burn_frozen":false}}]}}\n'
    ;;
  freeze|unfreeze|set-sponsor|fund-float|register)
    echo "dry run: simulated in 0.1s"
    ;;
  *)
    echo "dry run: simulated in 0.1s"
    ;;
esac
"#
    );
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    (cli, wallet_dir)
}

// ── Operation 1: Plan / Make a Deposit ─────────────────────────────────────

#[test]
fn r7_deposit_cli_request_restart_landed_and_not_landed() {
    let dir = temp_dir("dep-cli");
    let acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let (cli, wallet_dir) = write_fake_cli(&dir, acct);
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let eth_state = Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id: util::hex32(&dep.cfg_id).unwrap(),
        latest: 12_200_100,
        finalized: 12_200_050,
        token_decimals: 18,
        token_denoms: vec![10u128.pow(16), 10u128.pow(17), 10u128.pow(18)],
        ..Default::default()
    }));
    let eth = R7Eth(eth_state.clone());
    let lez = Arc::new(R7Lez(Mutex::new(R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        ..Default::default()
    })));
    {
        let bp = util::lez_account(&dep.bridge_program).unwrap();
        lez.0.lock().unwrap().accounts.insert(
            lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
            r7_config_account(&dep.bridge_program, &encode_standin_config(&dep, 0), 100_000_000),
        );
    }

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.set_wallet_mode("cli".into()));
    ok(&b.set_cli(cli.display().to_string(), wallet_dir.display().to_string()));
    ok(&b.use_deployment(dep.name.clone()));

    let req = ok(&b.make_deposit_request("ETH".into(), "0".into(), acct.into()));
    let dep_id = req["deposit"]["id"].as_str().unwrap().to_owned();
    let code_before = req["request"].as_str().unwrap().to_owned();
    let commitment = util::hex32(req["commitment"].as_str().unwrap()).unwrap();

    // Secret + deployment + request were all written atomically (mode 0600) BEFORE reply returned.
    let pos_path = dir.join("positions.json");
    assert_eq!(std::fs::metadata(&pos_path).unwrap().permissions().mode() & 0o777, 0o600);
    let stored = b.store().deposit(&dep_id).unwrap();
    assert!(stored["secret"].as_str().is_some_and(|s| s.starts_with("0x") && s.len() == 66));
    assert_eq!(stored["deployment"], dep.name);
    assert_eq!(stored["request"], code_before);

    // Drop and restart the module over the same data folder.
    drop(b);

    // Case A: deposit did NOT land on Ethereum yet.
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let list_a = ok(&b2.deposits());
    assert_eq!(list_a["deposits"][0]["id"], dep_id);
    assert_eq!(list_a["deposits"][0]["stage"], "requested");
    let rebuilt = ok(&b2.receive_request(dep_id.clone()));
    assert_eq!(rebuilt["request"], code_before, "same deposit code/QR reproduced without creating a new secret");

    // Case B: deposit LANDED on Ethereum at a new block (after previous finalized 12_200_050).
    let leaf = store::deposit_leaf(&util::hex32(&dep.cfg_id).unwrap(), &[0u8; 20], 10u128.pow(16), &commitment);
    let root = relayed::merkle_root(&leaf, 0, &relayed::merkle_path(&[leaf], 0));
    {
        let mut es = eth_state.lock().unwrap();
        es.deposit_logs.push(encode_deposit_log(
            &dep.vault,
            &[0u8; 20],
            0,
            &commitment,
            0,
            &root,
            12_200_070,
        ));
        es.finalized = 12_200_100;
        es.latest = 12_200_120;
    }
    drop(b2);
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let list_b = ok(&b3.deposits());
    assert_eq!(list_b["deposits"][0]["stage"], "finalized");
    assert_eq!(list_b["deposits"][0]["leaf_index"], 0);
    assert_eq!(list_b["deposits"][0]["block"], 12_200_070);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_deposit_names_request_restart_landed_and_not_landed() {
    stand_in::reset();
    let dir = temp_dir("dep-names");
    let pub_acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let written = format!("Public/{pub_acct}");
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": written, "account_kind": "public" }] }));
    setup_r7_app_secret();

    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let eth_state = Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id: util::hex32(&dep.cfg_id).unwrap(),
        latest: 12_200_100,
        finalized: 12_200_050,
        token_decimals: 18,
        token_denoms: vec![10u128.pow(16), 10u128.pow(17), 10u128.pow(18)],
        ..Default::default()
    }));
    let eth = R7Eth(eth_state.clone());
    let lez = Arc::new(R7Lez(Mutex::new(R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        ..Default::default()
    })));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    lez.0.lock().unwrap().accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &encode_standin_config(&dep, 0), 100_000_000),
    );

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(dep.name.clone()));

    let req = ok(&b.make_public_deposit_request("ETH".into(), "0".into(), pub_acct.into(), "true".into()));
    let dep_id = req["deposit"]["id"].as_str().unwrap().to_owned();
    let code_before = req["request"].as_str().unwrap().to_owned();
    let commitment = util::hex32(req["commitment"].as_str().unwrap()).unwrap();

    // Key index + commitment + nullifiers + deployment + request are on disk (mode 0600); no raw secret.
    let stored = b.store().deposit(&dep_id).unwrap();
    assert_eq!(stored["key_index"], 0);
    assert!(stored.get("secret").is_none());
    assert_eq!(stored["deployment"], dep.name);
    assert_eq!(stored["request"], code_before);
    drop(b);

    // Case A: deposit did NOT land yet.
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let st_a = ok(&b2.receive_status(dep_id.clone()));
    assert_eq!(st_a["stage"], "requested");
    let rebuilt = ok(&b2.receive_request(dep_id.clone()));
    assert_eq!(rebuilt["request"], code_before);
    // Asking for another deposit picks index 1, never reusing index 0.
    let req2 = ok(&b2.make_public_deposit_request("ETH".into(), "0".into(), pub_acct.into(), "true".into()));
    assert_eq!(req2["derivation"]["index"], 1);
    assert_ne!(req2["commitment"], req["commitment"]);

    // Case B: deposit LANDED on Ethereum at a new block (after previous finalized 12_200_050) and its root is recorded on LEZ.
    let leaf = store::deposit_leaf(&util::hex32(&dep.cfg_id).unwrap(), &[0u8; 20], 10u128.pow(16), &commitment);
    let root = relayed::merkle_root(&leaf, 0, &relayed::merkle_path(&[leaf], 0));
    {
        let mut es = eth_state.lock().unwrap();
        es.deposit_logs.push(encode_deposit_log(
            &dep.vault,
            &[0u8; 20],
            0,
            &commitment,
            0,
            &root,
            12_200_070,
        ));
        es.finalized = 12_200_100;
        es.latest = 12_200_120;
    }
    lez.0.lock().unwrap().accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::root_seed(&root))),
        r7_actor_account(&dep.bridge_program, &[1]),
    );
    drop(b2);
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let st_b = ok(&b3.receive_status(dep_id.clone()));
    assert_eq!(st_b["stage"], "waiting", "{st_b}");
    assert_eq!(st_b["leaf"], 0);

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Operation 2: Claim a Deposit (Names Wallet private + CLI wallet) ───────

fn setup_v8_claim_world(tag: &str) -> (PathBuf, Deployment, String, [u8; 32], [u8; 32], R7Eth, Arc<R7Lez>) {
    let dir = temp_dir(tag);
    let dep = Deployment::from_json(&serde_json::from_str::<Value>(V8_FIXTURE).unwrap()).unwrap();
    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let secret = sha256(&[b"r7-v8-claim-secret", tag.as_bytes()]);
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();
    let tok = &dep.tokens[1]; // dUSDC
    let denom = tok.denoms[0];
    let c0 = attested::commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let leaf = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c0);
    let root = relayed::merkle_root(&leaf, 0, &relayed::merkle_path(&[leaf], 0));
    let slot = attested::deposit_root_slot_key(&root, 83);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&dep.vault, &slot, 1);

    let anchor_number = 12_200_200u64;
    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("0x{anchor_number:x}"),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208",
        "timestamp": "0x6b2bc4d4",
        "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)),
        "nonce": "0x0000000000000000",
        "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)),
        "blobGasUsed": "0x0",
        "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let header_rlp = attested::encode_header_rlp(&header_json).unwrap();
    let anchor_hash = util::keccak(&header_rlp);
    header_json["hash"] = json!(hex0x(&anchor_hash));

    let deposit_log = encode_deposit_log(&dep.vault, &tok.eth_token, 0, &c0, 0, &root, 12_200_100);
    let eth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id,
        latest: 12_200_350,
        finalized: 12_200_300,
        deposit_logs: vec![deposit_log],
        header_json: Some(header_json),
        proof_json: Some(proof_json),
        token_decimals: 6,
        token_denoms: tok.denoms.clone(),
        ..Default::default()
    })));

    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let ap = util::lez_account(&dep.attest_program).unwrap();
    let ai = util::hex32(&dep.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    store_bytes.extend_from_slice(&[0x11; 32]);
    store_bytes.extend_from_slice(&[0x22; 32]);
    store_bytes.extend_from_slice(&[0x33; 32]);
    store_bytes.extend_from_slice(&[0x44; 32]);
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); // state_root = None
    store_bytes.push(0); // anchor_block_number = None
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0); // next_committee = None
    store_bytes.extend_from_slice(&180u64.to_le_bytes());

    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    anchor_bytes.push(0); // BlockHash
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);

    let anchor_pda = lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash));
    let nf = attested::nullifier(&secret, &claimer, &tok.eth_token, denom);

    let mut lez_state = R7LezState {
        channel: dep.bridge["lez_chain_id"].as_str().unwrap().trim_start_matches("0x").to_owned(),
        ..Default::default()
    };
    lez_state.accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &encode_attested_config(&dep, 1_500_000), 100_000_000),
    );
    lez_state.accounts.insert(
        lez::b58(&lez::attest_store_pda(&ap, &ai)),
        r7_actor_account(&dep.attest_program, &store_bytes),
    );
    lez_state.accounts.insert(
        anchor_pda,
        r7_actor_account(&dep.attest_program, &anchor_bytes),
    );
    let lez = Arc::new(R7Lez(Mutex::new(lez_state)));

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let mut d = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer_str, "private", &hex0x(&c0), &hex0x(&secret), "imported");
    d["chain_id"] = json!(dep.chain_id);
    d["vault"] = json!(eth::addr_hex(&dep.vault));
    d["deployment"] = json!(dep.name);
    let dep_id = d["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(d).unwrap();
    drop(b);

    (dir, dep, dep_id, secret, nf, eth, lez)
}

#[test]
fn r7_claim_names_interrupted_mid_propose_restart_landed_and_not_landed() {
    stand_in::reset();
    let (dir, dep, dep_id, _secret, nf, eth, lez) = setup_v8_claim_world("claim-names-mid");
    let claimer = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));

    // Verify private_uncertain is ALREADY written to wallet.json BEFORE propose_private_call returns!
    let wpath = dir.join("wallet.json");
    let saw_pre_marker = Arc::new(Mutex::new(false));
    let saw_clone = saw_pre_marker.clone();
    let dep_id_copy = dep_id.clone();
    stand_in::handle("propose_private_call", move |_| {
        let wst: Value = serde_json::from_str(&std::fs::read_to_string(&wpath).unwrap()).unwrap();
        if wst["private_uncertain"][format!("claim:{dep_id_copy}")].as_u64().is_some() {
            *saw_clone.lock().unwrap() = true;
        }
        Value::from(stand_in::NO_ANSWER)
    });

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    let e = err(&b.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert!(e.contains("didn't answer in time"), "{e}");
    assert!(*saw_pre_marker.lock().unwrap(), "private_uncertain must be on disk BEFORE propose_private_call runs");
    assert_eq!(stand_in::count("propose_private_call"), 1);
    drop(b);

    // Case A (restart, did NOT land on LEZ): calling claim again refuses without re-proposing!
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let e2 = err(&b2.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert!(e2.contains("doesn't propose it again"), "{e2}");
    assert_eq!(stand_in::count("propose_private_call"), 1, "must not propose a second time after restart");
    drop(b2);

    // Case B (restart, claim LANDED on LEZ — nullifier PDA spent): even with after_uncertain=true,
    // on-chain nullifier check refuses with already_claimed and proposes nothing!
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    lez.0.lock().unwrap().accounts.insert(lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&nf))), r7_actor_account(&dep.bridge_program, &[1]));
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let e3 = err(&b3.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true, "after_uncertain": true }).to_string()));
    assert!(e3.contains("claimed already"), "{e3}");
    assert_eq!(stand_in::count("propose_private_call"), 1, "landed claim must never be re-proposed");
    assert_eq!(b3.store().deposit(&dep_id).unwrap()["claimed"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_claim_names_in_flight_job_restart_landed_and_not_landed() {
    stand_in::reset();
    let (dir, dep, dep_id, _secret, nf, eth, lez) = setup_v8_claim_world("claim-names-job");
    let claimer = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));
    stand_in::answer("propose_private_call", json!({ "request": "req-priv-1", "state": "pending", "check": "ready" }));
    stand_in::answer("request_status", json!({ "request": "req-priv-1", "state": "running", "phase": "prove" }));

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    let j1 = ok(&b.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    let jid = j1["id"].as_str().unwrap().to_owned();
    assert_eq!(j1["state"], "running");
    assert_eq!(stand_in::count("propose_private_call"), 1);
    drop(b);

    // Case A (restart while wallet is still proving — not landed yet):
    // job() shows proving, and calling claim() returns the SAME running job without re-proposing!
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let j2 = ok(&b2.job(jid.clone()));
    assert_eq!((j2["state"].as_str(), j2["phase"].as_str()), (Some("running"), Some("prove")));
    let again = ok(&b2.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(again["id"], jid);
    assert_eq!(stand_in::count("propose_private_call"), 1, "running job must never propose twice");
    drop(b2);

    // Case B (restart after wallet finished & claim landed on LEZ):
    stand_in::answer("request_status", json!({ "request": "req-priv-1", "state": "done", "tx": "0xdeadbeef" }));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    lez.0.lock().unwrap().accounts.insert(lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&nf))), r7_actor_account(&dep.bridge_program, &[1]));
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let j3 = ok(&b3.job(jid.clone()));
    assert_eq!(j3["state"], "done");
    let deps = ok(&b3.deposits());
    assert_eq!(deps["deposits"][0]["stage"], "claimed");
    let e = err(&b3.claim(dep_id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert!(e.contains("claimed already"), "{e}");
    assert_eq!(stand_in::count("propose_private_call"), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_claim_cli_job_restart_landed_and_unwatched_unknown() {
    let dir = temp_dir("claim-cli-job");
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let jdir = jobs::jobs_dir(&dir);
    util::private_dir(&jdir).unwrap();

    // Case A: unwatched CLI claim job whose log says it landed ("applied in block 4998").
    let jid_landed = "claim-1000";
    util::write_private(
        &jdir.join(format!("{jid_landed}.json")),
        json!({
            "id": jid_landed, "kind": "claim", "subject": "dep-aabbccddeeff", "state": "running",
            "phase": "submit", "phases": [{ "phase": "fetch", "at": 1000 }], "started": 1000,
            "finished": null, "paused_ms": 0, "paused_since": null, "pid": 999_999_991u64, "pgid": 999_999_991u64,
            "step": 0, "steps": 1, "dry_run": false, "guarded": true, "prove_estimate_s": 671,
            "peak_estimate_mb": 9403, "peak_rss_mb": 0, "exit": null, "error": null, "result": null,
            "cancel_requested": false, "meta": {}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    util::write_private(&jdir.join(format!("{jid_landed}.log")), b"tx aaaa\napplied in block 4998\n").unwrap();

    // Case B: unwatched CLI claim job whose process vanished mid-submit (no applied/Error line).
    let jid_unknown = "claim-2000";
    util::write_private(
        &jdir.join(format!("{jid_unknown}.json")),
        json!({
            "id": jid_unknown, "kind": "claim", "subject": "dep-112233445566", "state": "running",
            "phase": "submit", "phases": [{ "phase": "fetch", "at": 2000 }], "started": 2000,
            "finished": null, "paused_ms": 0, "paused_since": null, "pid": 999_999_992u64, "pgid": 999_999_992u64,
            "step": 0, "steps": 1, "dry_run": false, "guarded": true, "prove_estimate_s": 671,
            "peak_estimate_mb": 9403, "peak_rss_mb": 0, "exit": null, "error": null, "result": null,
            "cancel_requested": false, "meta": {}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    util::write_private(&jdir.join(format!("{jid_unknown}.log")), b"proved and submitted in 600s\n").unwrap();

    let mut b = new_bridge(dir.clone());
    b.cfg.deployment = dep;
    let s_landed = ok(&b.job(jid_landed.into()));
    assert_eq!(s_landed["state"], "done", "{s_landed}");
    assert_eq!(s_landed["result"]["block"], 4998);

    let s_unknown = ok(&b.job(jid_unknown.into()));
    assert_eq!(s_unknown["state"], "unknown", "{s_unknown}");
    assert!(s_unknown["note"].as_str().unwrap().contains("check your holdings"), "{s_unknown}");

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Operation 3: Relayed Claim ─────────────────────────────────────────────

struct RelayedR7World {
    dir: PathBuf,
    dep: Deployment,
    claim_text: String,
    nullifier: [u8; 32],
    acct: String,
    eth: R7Eth,
    lez: Arc<R7Lez>,
}

fn setup_relayed_r7_world(tag: &str) -> RelayedR7World {
    let dir = temp_dir(tag);
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();
    let acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC".to_owned();
    let acct_bytes = util::lez_account(&acct).unwrap();
    let k = sha256(&[b"r7-relayed-key", tag.as_bytes()]);
    let denom = 10u128.pow(16);
    let comm = wallet::deposit_commitment(&k, &acct_bytes, &[0u8; 20], denom, &cfg_id);
    let leaf = store::deposit_leaf(&cfg_id, &[0u8; 20], denom, &comm);
    let root = relayed::merkle_root(&leaf, 0, &relayed::merkle_path(&[leaf], 0));
    let nullifier = relayed::claim_nullifier(&k, &acct_bytes, &[0u8; 20], denom);

    let eth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id,
        latest: 12_200_100,
        finalized: 12_200_050,
        deposit_logs: vec![encode_deposit_log(&dep.vault, &[0u8; 20], 0, &comm, 0, &root, 12_200_020)],
        token_decimals: 18,
        token_denoms: vec![denom, denom * 10, denom * 100],
        ..Default::default()
    })));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let mut lez_state = R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        ..Default::default()
    };
    lez_state.accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &encode_standin_config(&dep, 0), 100_000_000),
    );
    lez_state.accounts.insert(lez::b58(&lez::pda(&bp, &lez::root_seed(&root))), r7_actor_account(&dep.bridge_program, &[1]));
    let lez = Arc::new(R7Lez(Mutex::new(lez_state)));

    let claim_text = json!({
        "format": relayed::CLAIM_FILE_FORMAT, "version": 1, "chainId": dep.chain_id.to_string(),
        "vault": hex0x(&dep.vault), "cfgId": dep.cfg_id,
        "token": { "address": eth::addr_hex(&[0u8; 20]), "symbol": "ETH", "decimals": 18 },
        "denominationIndex": 0, "amount": denom.to_string(),
        "logosAccount": format!("Public/{acct}"), "claimKey": hex0x(&k), "commitment": hex0x(&comm),
    })
    .to_string();

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(dep.name.clone()));
    drop(b);

    RelayedR7World { dir, dep, claim_text, nullifier, acct, eth, lez }
}

#[test]
fn r7_relayed_claim_interrupted_mid_declare_and_propose_restart() {
    stand_in::reset();
    let w = setup_relayed_r7_world("rel-mid");
    let written = format!("Public/{}", w.acct);
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": written, "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": R7_CHANNEL } }));

    // 1. Mid-declare_programs: verify wallet.json ALREADY has relay_uncertain["declare"] BEFORE call returns!
    let wpath = w.dir.join("wallet.json");
    let saw_decl_marker = Arc::new(Mutex::new(false));
    let saw_decl = saw_decl_marker.clone();
    stand_in::handle("declare_programs", move |_| {
        let wst: Value = serde_json::from_str(&std::fs::read_to_string(&wpath).unwrap()).unwrap();
        if wst["relay_uncertain"]["declare"].as_u64().is_some() {
            *saw_decl.lock().unwrap() = true;
        }
        Value::from(stand_in::NO_ANSWER)
    });

    let mut b = new_bridge(w.dir.clone());
    attach_mocks(&mut b, &w.eth, &w.lez);
    let chk = ok(&b.relayed_claim_check(w.claim_text.clone()));
    let cid = chk["id"].as_str().unwrap().to_owned();
    let early_opts = json!({ "claim_early": true, "confirm_weaker": true }).to_string();
    let r = ok(&b.relayed_claim(cid.clone(), early_opts.clone()));
    assert_eq!((r["needs"].as_str(), r["uncertain"].as_str()), (Some("uncertain"), Some("declare")));
    assert!(*saw_decl_marker.lock().unwrap(), "relay_uncertain[declare] must be saved BEFORE declare_programs");
    drop(b);

    // After restart, checking & claiming still sees uncertain declare and never re-declares.
    let mut b2 = new_bridge(w.dir.clone());
    attach_mocks(&mut b2, &w.eth, &w.lez);
    let chk2 = ok(&b2.relayed_claim_check(w.claim_text.clone()));
    assert_eq!(chk2["id"], cid);
    let r2 = ok(&b2.relayed_claim(cid.clone(), early_opts.clone()));
    assert_eq!((r2["needs"].as_str(), r2["uncertain"].as_str()), (Some("uncertain"), Some("declare")));
    assert_eq!(stand_in::count("declare_programs"), 1);

    // 2. Mid-propose_relayed_call: verify relay_uncertain["propose:{cid}"] is on disk BEFORE call returns!
    let wpath2 = w.dir.join("wallet.json");
    let saw_prop_marker = Arc::new(Mutex::new(false));
    let saw_prop = saw_prop_marker.clone();
    let cid_copy = cid.clone();
    stand_in::handle("propose_relayed_call", move |_| {
        let wst: Value = serde_json::from_str(&std::fs::read_to_string(&wpath2).unwrap()).unwrap();
        if wst["relay_uncertain"][format!("propose:{cid_copy}")].as_u64().is_some() {
            *saw_prop.lock().unwrap() = true;
        }
        Value::from(stand_in::NO_ANSWER)
    });
    let r3 = ok(&b2.relayed_claim(cid.clone(), json!({ "after_uncertain": true }).to_string()));
    assert_eq!(r3["needs"], "uncertain");
    assert_eq!(r3["uncertain"], format!("propose:{cid}"));
    assert!(*saw_prop_marker.lock().unwrap(), "relay_uncertain[propose] must be saved BEFORE propose_relayed_call");
    assert_eq!(stand_in::count("propose_relayed_call"), 1);
    drop(b2);

    // Restart Case A (didn't land): re-check + claim sees uncertain and refuses to re-propose.
    let mut b3 = new_bridge(w.dir.clone());
    attach_mocks(&mut b3, &w.eth, &w.lez);
    ok(&b3.relayed_claim_check(w.claim_text.clone()));
    let r4 = ok(&b3.relayed_claim(cid.clone(), "{}".into()));
    assert_eq!(r4["needs"], "uncertain");
    assert_eq!(stand_in::count("propose_relayed_call"), 1);
    drop(b3);

    // Restart Case B (landed on LEZ): re-check checks nullifier PDA and refuses with already_claimed!
    let bp = util::lez_account(&w.dep.bridge_program).unwrap();
    w.lez.0.lock().unwrap().accounts.insert(lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&w.nullifier))), r7_actor_account(&w.dep.bridge_program, &[1]));
    let mut b4 = new_bridge(w.dir.clone());
    attach_mocks(&mut b4, &w.eth, &w.lez);
    let chk_landed = ok(&b4.relayed_claim_check(w.claim_text.clone()));
    assert_eq!(chk_landed["ok"], false);
    assert_eq!(chk_landed["error"]["code"], "already_claimed");
    assert_eq!(stand_in::count("propose_relayed_call"), 1);

    let _ = std::fs::remove_dir_all(&w.dir);
}

#[test]
fn r7_relayed_claim_restart_during_approve_relay_and_confirm() {
    stand_in::reset();
    let w = setup_relayed_r7_world("rel-phases");
    let written = format!("Public/{}", w.acct);
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": written, "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": R7_CHANNEL } }));

    // Pre-mark programs declared.
    {
        let b0 = new_bridge(w.dir.clone());
        let mut st = b0.wstate().unwrap();
        st["relay_declared"] = json!({ "programs": [w.dep.bridge_program, w.dep.token_program], "request": null, "proven": true });
        b0.put_wstate(&st).unwrap();
    }

    stand_in::answer("propose_relayed_call", json!({ "request": "rel-req-1", "state": "pending" }));
    stand_in::answer("request_status", json!({ "request": "rel-req-1", "state": "pending" }));

    // 1. Restart during phase `approve`.
    let mut b = new_bridge(w.dir.clone());
    attach_mocks(&mut b, &w.eth, &w.lez);
    let chk = ok(&b.relayed_claim_check(w.claim_text.clone()));
    let cid = chk["id"].as_str().unwrap().to_owned();
    let job = ok(&b.relayed_claim(cid.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    let jid = job["id"].as_str().unwrap().to_owned();
    assert_eq!(job["phase"], "approve");
    drop(b);

    let mut b2 = new_bridge(w.dir.clone());
    attach_mocks(&mut b2, &w.eth, &w.lez);
    let listed = ok(&b2.relayed_claims());
    assert_eq!(listed[0]["id"], jid);
    assert_eq!(listed[0]["phase"], "approve");
    // Calling relayed_claim again returns existing running job (0 new proposals).
    let same = ok(&b2.relayed_claim(cid.clone(), "{}".into()));
    assert_eq!(same["id"], jid);
    assert_eq!(stand_in::count("propose_relayed_call"), 1);

    // 2. Restart during phase `relay` (signed tx lost from memory), BOTH landed and not landed!
    // Force persisted job into phase `relay` with `may_have_posted`/`posted_at`/`post_block` set
    // (simulating crash mid-relay post).
    let clock = crate::retry::clock::FakeClock::new(util::now_ms());
    let post_tip = w.lez.0.lock().unwrap().tip;
    {
        let mut st = b2.wstate().unwrap();
        let j = st["relayed_jobs"].as_array_mut().unwrap().iter_mut().find(|x| x["id"] == jid).unwrap();
        j["phase"] = json!("relay");
        j["may_have_posted"] = json!(true);
        j["posted_at"] = json!(clock.now_ms());
        j["post_block"] = json!(post_tip);
        b2.put_wstate(&st).unwrap();
    }
    drop(b2);

    // Case 2a (bridge_app host, did NOT land on LEZ yet): waits while confirm patience hasn't
    // elapsed, then fetches signed tx from wallet and relays once once blocks + time pass.
    stand_in::answer("request_status", json!({ "request": "rel-req-1", "state": "done", "transaction": "deadbeef" }));
    let mut b3 = new_bridge(w.dir.clone());
    attach_mocks(&mut b3, &w.eth, &w.lez);
    let s0 = ok(&b3.relayed_claim_status(jid.clone()));
    assert_eq!(s0["phase"], "relay");
    assert_eq!(w.lez.0.lock().unwrap().relay_claims.len(), 0, "must wait while mid-post may still be in flight");
    // Advance past confirm patience (blocks + wall time since restart AND call timeout + 75 s
    // floor since posted_at) with nullifier still unspent:
    // first at 80 s it MUST still wait; once 150 s + 75 s = 225 s pass, it retrieves the signed
    // tx from wallet into memory and relays to confirm.
    w.lez.0.lock().unwrap().tip = post_tip + relayed::CONFIRM_PATIENCE_BLOCKS;
    clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    let s_early = ok(&b3.relayed_claim_status(jid.clone()));
    assert_eq!(s_early["phase"], "relay");
    assert_eq!(w.lez.0.lock().unwrap().relay_claims.len(), 0, "restart mid-post must honour call timeout + 75 s floor");
    clock.advance_ms(relayed::RELAY_CALL_TIMEOUT_MS);
    let s1 = ok(&b3.relayed_claim_status(jid.clone()));
    assert_eq!(s1["phase"], "relay");
    let s2 = ok(&b3.relayed_claim_status(jid.clone()));
    assert_eq!(s2["phase"], "confirm");
    assert_eq!(w.lez.0.lock().unwrap().relay_claims.len(), 1);
    let tx_hash = s2["tx"].as_str().unwrap().to_owned();
    drop(clock);

    // 3. Restart during phase `confirm`:
    drop(b3);
    // Case 3a (didn't land yet): stays running in confirm, 0 extra relay posts.
    let mut b4 = new_bridge(w.dir.clone());
    attach_mocks(&mut b4, &w.eth, &w.lez);
    let c_wait = ok(&b4.relayed_claim_status(jid.clone()));
    assert_eq!((c_wait["state"].as_str(), c_wait["phase"].as_str()), (Some("running"), Some("confirm")));
    assert_eq!(w.lez.0.lock().unwrap().relay_claims.len(), 1);

    // Case 3b (landed on LEZ): settles to done with block and balance, 0 extra relay posts.
    let bp = util::lez_account(&w.dep.bridge_program).unwrap();
    {
        let mut ls = w.lez.0.lock().unwrap();
        ls.tx_blocks.insert(tx_hash.clone(), 4802);
        ls.accounts.insert(lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&w.nullifier))), r7_actor_account(&w.dep.bridge_program, &[1]));
        ls.accounts.insert(
            w.acct.clone(),
            r7_actor_account(&w.dep.token_program, &r7_holding(&w.dep.tokens[0].definition, 10u128.pow(16))),
        );
    }
    let c_done = ok(&b4.relayed_claim_status(jid.clone()));
    assert_eq!((c_done["state"].as_str(), c_done["phase"].as_str(), c_done["block"].as_u64()), (Some("done"), Some("done"), Some(4802)));
    assert_eq!(w.lez.0.lock().unwrap().relay_claims.len(), 1);
    drop(b4);

    // Case 2b & 2c: Restart during phase `relay` when claim ALREADY LANDED on LEZ (both bridge_app and names_app hosts)!
    // Neither host may call bridge_relayClaim again or ask for sign_again!
    for host in ["bridge_app", "names_app"] {
        let jid_h = format!("rc-job-landed-{host}");
        {
            let b_tmp = new_bridge(w.dir.clone());
            let mut st = b_tmp.wstate().unwrap();
            st["relayed_jobs"].as_array_mut().unwrap().push(json!({
                "id": jid_h, "kind": "relayed_claim", "check": cid, "request": if host == "bridge_app" { json!("rel-req-1") } else { Value::Null },
                "account": format!("Public/{}", w.acct),
                "meta": {
                    "symbol": "ETH", "decimals": 18, "amount_text": "0.01 ETH",
                    "definition": w.dep.tokens[0].definition, "token_program": w.dep.token_program,
                    "nullifier": hex0x(&w.nullifier), "payer": R7_PAYER,
                    "bridge": w.dep.bridge_program, "deployment": w.dep.name,
                },
                "network": w.dep.network, "started": util::now_ms(), "finished": null,
                "state": "running", "phase": "relay", "host": host, "posted_at": util::now_ms(),
                "proposals": 1, "resigns": 0, "busy": 0, "tx": null, "block": null, "error": null, "result": null, "note": null,
            }));
            b_tmp.put_wstate(&st).unwrap();
        }
        let mut b_fresh = new_bridge(w.dir.clone());
        attach_mocks(&mut b_fresh, &w.eth, &w.lez);
        let settled = ok(&b_fresh.relayed_claim_status(jid_h));
        assert_eq!(settled["state"], "done", "host={host}: {settled}");
        assert_eq!(settled["phase"], "done", "host={host}: {settled}");
        assert!(settled["needs"].is_null(), "host={host} must not ask sign_again when already landed: {settled}");
        assert_eq!(w.lez.0.lock().unwrap().relay_claims.len(), 1, "must NOT re-relay landed claim for host={host}");
    }

    // Case 2d (names_app host, did NOT land on LEZ): asks sign_again cleanly.
    w.lez.0.lock().unwrap().accounts.remove(&lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&w.nullifier))));
    let jid_na = "rc-job-unlanded-names-app";
    {
        let b_tmp = new_bridge(w.dir.clone());
        let mut st = b_tmp.wstate().unwrap();
        st["relayed_jobs"].as_array_mut().unwrap().push(json!({
            "id": jid_na, "kind": "relayed_claim", "check": cid, "request": null,
            "account": format!("Public/{}", w.acct),
            "meta": {
                "symbol": "ETH", "decimals": 18, "amount_text": "0.01 ETH",
                "definition": w.dep.tokens[0].definition, "token_program": w.dep.token_program,
                "nullifier": hex0x(&w.nullifier), "payer": R7_PAYER,
                "bridge": w.dep.bridge_program, "deployment": w.dep.name,
            },
            "network": w.dep.network, "started": util::now_ms(), "finished": null,
            "state": "running", "phase": "relay", "host": "names_app",
            "proposals": 0, "resigns": 0, "busy": 0, "tx": null, "block": null, "error": null, "result": null, "note": null,
        }));
        b_tmp.put_wstate(&st).unwrap();
    }
    let mut b_na = new_bridge(w.dir.clone());
    attach_mocks(&mut b_na, &w.eth, &w.lez);
    let na_st = ok(&b_na.relayed_claim_status(jid_na.into()));
    assert_eq!(na_st["needs"], "sign_again", "{na_st}");

    let _ = std::fs::remove_dir_all(&w.dir);
}

// ── Operation 4: Redeem / Burn on LEZ ──────────────────────────────────────

fn r7_block_with_commitments(dep: &Deployment, commitments: &[[u8; 32]]) -> Vec<u8> {
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let cfg_pda = lez::pda(&bp, &lez::CONFIG_SEED);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&cfg_pda);
    for c in commitments {
        bytes.extend_from_slice(c);
    }
    bytes
}

#[test]
fn r7_redeem_names_private_interrupted_mid_propose_restart_landed_and_not_landed() {
    stand_in::reset();
    let dir = temp_dir("redeem-names-mid");
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let priv_acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let eth_to = "0x00000000000000000000000000000000000000be";
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{priv_acct}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));
    setup_r7_app_secret();

    let eth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id: util::hex32(&dep.cfg_id).unwrap(),
        latest: 12_200_100,
        finalized: 12_200_050,
        token_decimals: 6,
        token_denoms: vec![100_000_000, 1_000_000_000, 10_000_000_000],
        release_image_id: [0x33; 32],
        verifier_addr: [0x44; 20],
        ..Default::default()
    })));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let genesis = dep.bridge["genesis_lez_block"].as_u64().unwrap_or(1);
    let mut lez_state = R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        tip: genesis + 10,
        ..Default::default()
    };
    lez_state.accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &encode_standin_config(&dep, 0), 100_000_000),
    );
    let lez = Arc::new(R7Lez(Mutex::new(lez_state)));

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(dep.name.clone()));

    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), eth_to.into(), "0".into()));
    let pid = plan["id"].as_str().unwrap().to_owned();
    let e0 = util::hex32(plan["pieces"][0]["exit_commitment"].as_str().unwrap()).unwrap();
    assert_eq!(plan["pieces"][0]["key_index"], 0);

    // Verify BOTH positions.json (request="unanswered") AND wallet.json (exit_next=1) are on disk
    // BEFORE propose_private_call returns!
    let ppath = dir.join("positions.json");
    let wpath = dir.join("wallet.json");
    let saw_pre = Arc::new(Mutex::new((false, false)));
    let saw_pre_c = saw_pre.clone();
    let pid_c = pid.clone();
    stand_in::handle("propose_private_call", move |_| {
        let pos: Value = serde_json::from_str(&std::fs::read_to_string(&ppath).unwrap()).unwrap();
        let wst: Value = serde_json::from_str(&std::fs::read_to_string(&wpath).unwrap()).unwrap();
        let req_marked = pos["redeems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == pid_c)
            .is_some_and(|r| r["pieces"][0]["request"] == "unanswered");
        let next_advanced = wst["exit_next"].as_object().is_some_and(|m| m.values().any(|v| v == 1));
        *saw_pre_c.lock().unwrap() = (req_marked, next_advanced);
        Value::from(stand_in::NO_ANSWER)
    });

    let e_msg = err(&b.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_msg.contains("won't propose this piece again"), "{e_msg}");
    assert_eq!(*saw_pre.lock().unwrap(), (true, true), "both request=unanswered and exit_next=1 must be saved BEFORE propose_private_call");
    assert_eq!(stand_in::count("propose_private_call"), 1);
    drop(b);

    // Case A (restart, burn did NOT land on LEZ):
    // exits() shows stage "unanswered" with note; calling redeem(pid) refuses; a NEW plan takes key_index 1!
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let ex = ok(&b2.exits());
    assert_eq!(ex["exits"][0]["stage"], "unanswered", "{ex}");
    assert!(ex["exits"][0]["note"].as_str().unwrap().contains("check the Names app"), "{ex}");
    let e_again = err(&b2.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_again.contains("proposed already"), "{e_again}");
    assert_eq!(stand_in::count("propose_private_call"), 1);
    let plan2 = ok(&b2.plan_redeem("dUSDC".into(), "100".into(), eth_to.into(), "0".into()));
    assert_eq!(plan2["pieces"][0]["key_index"], 1, "new plan must never reuse unanswered index 0: {plan2}");
    drop(b2);

    // Case B (restart, burn LANDED on LEZ in block genesis+12):
    // Even if wallet.json exit_next were wiped (restored wallet) or a plan had E0 un-proposed,
    // LEZ block sync detects E0 on chain, refuses to propose it again, and marks it burned!
    {
        let mut ls = lez.0.lock().unwrap();
        ls.tip = genesis + 12;
        ls.blocks.insert(genesis + 12, r7_block_with_commitments(&dep, &[e0]));
    }
    // Reset piece 0 request to null in a test copy to simulate checking an un-proposed plan holding E0.
    {
        let b_tmp = new_bridge(dir.clone());
        let mut saved = b_tmp.store().redeem(&pid).unwrap();
        saved["pieces"][0]["request"] = Value::Null;
        b_tmp.store().put_redeem(saved).unwrap();
    }
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let e_burned = err(&b3.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_burned.contains("already burned") && e_burned.contains(&(genesis + 12).to_string()), "{e_burned}");
    assert_eq!(stand_in::count("propose_private_call"), 1, "already-burned exit must never be proposed");
    let ex_after = ok(&b3.exits());
    assert!(ex_after["exits"].as_array().unwrap().iter().any(|x| x["plan"] == pid && x["stage"] == "burned"), "{ex_after}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_redeem_cli_job_restart_landed_and_unwatched_unknown() {
    let dir = temp_dir("redeem-cli-job");
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let jdir = jobs::jobs_dir(&dir);
    util::private_dir(&jdir).unwrap();

    // Persist two CLI redeem plans with secrets (mode 0600).
    let store = Store::at(&dir);
    store
        .put_redeem(json!({
            "id": "rdm-landed", "symbol": "dUSDC", "eth_token": "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "eth_to": "0x00000000000000000000000000000000000000be", "exits_possible": true,
            "pieces": [{ "denom_text": "100", "receive_text": "100", "relay_fee_text": "0", "exit_commitment": "0xaa", "secret": "0x99", "burned": false }]
        }))
        .unwrap();
    store
        .put_redeem(json!({
            "id": "rdm-unknown", "symbol": "dUSDC", "eth_token": "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
            "eth_to": "0x00000000000000000000000000000000000000be", "exits_possible": true,
            "pieces": [{ "denom_text": "100", "receive_text": "100", "relay_fee_text": "0", "exit_commitment": "0xbb", "secret": "0x88", "burned": false }]
        }))
        .unwrap();

    // Job 1: unwatched real redeem whose log says applied in block 5100.
    util::write_private(
        &jdir.join("redeem-1000.json"),
        json!({
            "id": "redeem-1000", "kind": "redeem", "subject": "rdm-landed", "state": "running",
            "phase": "submit", "phases": [{ "phase": "fetch", "at": 1000 }], "started": 1000,
            "finished": null, "paused_ms": 0, "paused_since": null, "pid": 999_999_993u64, "pgid": 999_999_993u64,
            "step": 0, "steps": 1, "dry_run": false, "guarded": true, "prove_estimate_s": 690,
            "peak_estimate_mb": 9550, "peak_rss_mb": 0, "exit": null, "error": null, "result": null,
            "cancel_requested": false, "meta": {}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    util::write_private(&jdir.join("redeem-1000.log"), b"applied in block 5100\n").unwrap();

    // Job 2: unwatched real redeem whose log ended without applied/Error.
    util::write_private(
        &jdir.join("redeem-2000.json"),
        json!({
            "id": "redeem-2000", "kind": "redeem", "subject": "rdm-unknown", "state": "running",
            "phase": "submit", "phases": [{ "phase": "fetch", "at": 2000 }], "started": 2000,
            "finished": null, "paused_ms": 0, "paused_since": null, "pid": 999_999_994u64, "pgid": 999_999_994u64,
            "step": 0, "steps": 1, "dry_run": false, "guarded": true, "prove_estimate_s": 690,
            "peak_estimate_mb": 9550, "peak_rss_mb": 0, "exit": null, "error": null, "result": null,
            "cancel_requested": false, "meta": {}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    util::write_private(&jdir.join("redeem-2000.log"), b"proved and submitted in 650s\n").unwrap();

    let mut b = new_bridge(dir.clone());
    b.cfg.deployment = dep;
    b.cfg.wallet = "cli".into();
    let j_landed = ok(&b.job("redeem-1000".into()));
    assert_eq!(j_landed["state"], "done");
    let j_unknown = ok(&b.job("redeem-2000".into()));
    assert_eq!(j_unknown["state"], "unknown");
    let ex = ok(&b.exits());
    let rows = ex["exits"].as_array().unwrap();
    assert_eq!(rows.iter().find(|r| r["plan"] == "rdm-landed").unwrap()["stage"], "burned");
    assert!(!ex.to_string().contains("0x99") && !ex.to_string().contains("0x88"), "secrets never appear in exits()");

    let _ = std::fs::remove_dir_all(&dir);
}

fn setup_sendback_r7_world(tag: &str) -> (PathBuf, Deployment, String, String, R7Eth, Arc<R7Lez>) {
    let dir = temp_dir(tag);
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let pub_acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC".to_owned();
    let written = format!("Public/{pub_acct}");
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": written, "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": R7_CHANNEL }, "features": ["relayed_bridge_burn"] }));
    setup_r7_app_secret();

    let denom = 10u128.pow(16);
    let eth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id: util::hex32(&dep.cfg_id).unwrap(),
        latest: 12_200_100,
        finalized: 12_200_050,
        token_decimals: 18,
        token_denoms: vec![denom, denom * 10, denom * 100],
        exit_root: relayed::zero_hashes()[32],
        release_image_id: [0x33; 32],
        verifier_addr: [0x44; 20],
        ..Default::default()
    })));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let mut lez_state = R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        burns_enabled: true,
        tip: 500,
        settle_available: true,
        settle_status: json!({ "ok": true, "stage": "wrapping", "text": "Converting the proof for Ethereum (about 7 minutes)." }),
        ..Default::default()
    };
    lez_state.accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &encode_standin_config(&dep, 0), 100_000_000),
    );
    lez_state.accounts.insert(
        pub_acct.clone(),
        r7_actor_account(&dep.token_program, &r7_holding(&dep.tokens[0].definition, denom * 5)),
    );
    let lez = Arc::new(R7Lez(Mutex::new(lez_state)));

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(dep.name.clone()));
    // Mark programs declared so send_back_burn proceeds directly to propose_relayed_call.
    let mut st = b.wstate().unwrap();
    st["relay_declared"] = json!({ "programs": [dep.bridge_program, dep.token_program], "request": null, "proven": true });
    b.put_wstate(&st).unwrap();
    drop(b);

    (dir, dep, pub_acct, written, eth, lez)
}

#[test]
fn r7_send_back_burn_restart_mid_propose_and_mid_relay_landed_and_not_landed() {
    stand_in::reset();
    let (dir, dep, pub_acct, written, eth, lez) = setup_sendback_r7_world("sb-burn-mid");
    let denom = dep.tokens[0].denoms[0];
    let wd_code = withdraw::WithdrawTo {
        chain_id: dep.chain_id,
        vault: dep.vault,
        recipient: [0xab; 20],
        fee_choice: 0,
    }
    .encode();

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    let planned = ok(&b.send_back_plan("ETH".into(), "0".into(), written.clone(), wd_code.clone()));
    let sb_id = planned["id"].as_str().unwrap().to_owned();
    let exit_e = util::hex32(planned["exit_commitment"].as_str().unwrap()).unwrap();
    // exit_next=1 and send_backs record are already saved before send_back_plan returned.
    assert!(b.wstate().unwrap()["exit_next"].as_object().unwrap().values().any(|v| v == 1));
    assert_eq!(b.store().load().unwrap()["send_backs"][0]["id"], sb_id);

    // 1. Interrupt send_back_burn mid-propose_relayed_call: verify request="unanswered" is ALREADY on disk!
    let ppath = dir.join("positions.json");
    let saw_pre = Arc::new(Mutex::new(false));
    let saw_pre_c = saw_pre.clone();
    let sb_id_c = sb_id.clone();
    stand_in::handle("propose_relayed_call", move |_| {
        let pos: Value = serde_json::from_str(&std::fs::read_to_string(&ppath).unwrap()).unwrap();
        let marked = pos["send_backs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == sb_id_c)
            .is_some_and(|x| x["request"] == "unanswered" && x["stage"] == "approve");
        *saw_pre_c.lock().unwrap() = marked;
        Value::from(stand_in::NO_ANSWER)
    });
    let e_burn = err(&b.send_back_burn(sb_id.clone(), "{}".into()));
    assert!(e_burn.contains("won't propose it again"), "{e_burn}");
    assert!(*saw_pre.lock().unwrap(), "request=unanswered must be written BEFORE propose_relayed_call");
    assert_eq!(stand_in::count("propose_relayed_call"), 1);
    drop(b);

    // Restart Case A (burn did NOT land on LEZ): send_back_burn routes to status, 0 new proposals!
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let st_a = ok(&b2.send_back_burn(sb_id.clone(), "{}".into()));
    assert_eq!(st_a["stage"], "approve");
    assert_eq!(stand_in::count("propose_relayed_call"), 1, "must not propose burn twice after restart");

    // Restart Case B (burn LANDED on LEZ in block 505, no burn_tx): send_back_status finds E in block 505 -> "checking",
    // and send_back_submit refuses without calling bridge_relayBurn!
    {
        let mut ls = lez.0.lock().unwrap();
        ls.tip = 506;
        ls.blocks.insert(505, r7_block_with_commitments(&dep, &[exit_e]));
    }
    drop(b2);
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let st_b = ok(&b3.send_back_status(sb_id.clone()));
    assert_eq!((st_b["stage"].as_str(), st_b["burn_block"].as_u64()), (Some("checking"), Some(505)));
    let e_sub = err(&b3.send_back_submit(sb_id.clone(), "deadbeef".into()));
    assert!(e_sub.contains("block 505"), "{e_sub}");
    assert_eq!(lez.0.lock().unwrap().relay_burns.len(), 0);

    // 2. Restart mid-bridge_relayBurn (stage="approve", wallet says done + signed tx, burn_tx not yet saved):
    // Plan a second send-back (picks key_index=1 cleanly!).
    let planned2 = ok(&b3.send_back_plan("ETH".into(), "0".into(), written.clone(), wd_code));
    let sb2_id = planned2["id"].as_str().unwrap().to_owned();
    let exit_e2 = util::hex32(planned2["exit_commitment"].as_str().unwrap()).unwrap();
    stand_in::handle("propose_relayed_call", |_| stand_in::ok(json!({ "request": "burn-req-2", "state": "pending" })));
    stand_in::answer("request_status", json!({ "request": "burn-req-2", "state": "pending" }));
    let st2 = ok(&b3.send_back_burn(sb2_id.clone(), "{}".into()));
    assert_eq!(st2["stage"], "approve");
    drop(b3);

    // Case 2a: wallet finished signing AND an earlier relay post ALREADY LANDED in block 508 before restart!
    stand_in::answer("request_status", json!({ "request": "burn-req-2", "state": "done", "transaction": "cafebabe" }));
    {
        let mut ls = lez.0.lock().unwrap();
        ls.tip = 509;
        ls.blocks.insert(508, r7_block_with_commitments(&dep, &[exit_e2]));
    }
    let mut b4 = new_bridge(dir.clone());
    attach_mocks(&mut b4, &eth, &lez);
    let st2_landed = ok(&b4.send_back_status(sb2_id.clone()));
    assert_eq!((st2_landed["stage"].as_str(), st2_landed["burn_block"].as_u64()), (Some("checking"), Some(508)), "{st2_landed}");
    assert_eq!(lez.0.lock().unwrap().relay_burns.len(), 0, "must NOT re-relay already-landed burn");

    // Case 2b: reset sb2 back to approve with NO block containing exit_e2 -> relays ONCE, moves to burning,
    // and after another restart send_back_submit never calls bridge_relayBurn a second time!
    {
        let mut ls = lez.0.lock().unwrap();
        ls.blocks.remove(&508);
        ls.tip = 509;
    }
    {
        let mut all = b4.store().load().unwrap();
        let rec = all["send_backs"].as_array_mut().unwrap().iter_mut().find(|x| x["id"] == sb2_id).unwrap();
        rec["stage"] = json!("approve");
        rec["burn_block"] = Value::Null;
        rec["scanned_to"] = json!(507);
        b4.store().save(&all).unwrap();
    }
    drop(b4);
    let mut b5 = new_bridge(dir.clone());
    attach_mocks(&mut b5, &eth, &lez);
    let st2_burning = ok(&b5.send_back_status(sb2_id.clone()));
    assert_eq!(st2_burning["stage"], "burning", "{st2_burning}");
    assert_eq!(lez.0.lock().unwrap().relay_burns.len(), 1);
    drop(b5);
    let mut b6 = new_bridge(dir.clone());
    attach_mocks(&mut b6, &eth, &lez);
    let st2_dup = ok(&b6.send_back_submit(sb2_id.clone(), "cafebabe".into()));
    assert_eq!(st2_dup["stage"], "burning");
    assert_eq!(lez.0.lock().unwrap().relay_burns.len(), 1, "saved burn_tx prevents duplicate relayBurn");

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Operation 5: Exits and Release on Ethereum ─────────────────────────────

#[test]
fn r7_send_back_prove_settle_and_seal_restart_landed_and_not_landed() {
    stand_in::reset();
    let (dir, dep, _pub_acct, written, eth, lez) = setup_sendback_r7_world("sb-release");
    let wd_code = withdraw::WithdrawTo {
        chain_id: dep.chain_id,
        vault: dep.vault,
        recipient: [0xbc; 20],
        fee_choice: 0,
    }
    .encode();

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    let planned = ok(&b.send_back_plan("ETH".into(), "0".into(), written, wd_code));
    let sb_id = planned["id"].as_str().unwrap().to_owned();
    let rec = b.store().load().unwrap()["send_backs"][0].clone();
    let exit_leaf = util::hex32(rec["exit_leaf"].as_str().unwrap()).unwrap();
    let release_nf = util::hex32(rec["release_nullifier"].as_str().unwrap()).unwrap();
    let exit_root = sendback::root_of(&[exit_leaf]);

    // Put StateUpdated log on Ethereum recording this exit (releasable_at in the past).
    let mut upd_data = Vec::new();
    upd_data.extend([0u8; 32]); // prevState
    upd_data.extend([1u8; 32]); // newState
    upd_data.extend(exit_root);
    upd_data.extend(word_u64(0)); // firstExitIndex
    upd_data.extend(word_u64(0xa0)); // offset
    upd_data.extend(word_u64(1)); // len
    upd_data.extend(exit_leaf);
    {
        let mut es = eth.0.lock().unwrap();
        es.exit_count = 1;
        es.exit_root = exit_root;
        es.releasable_at = 1_000;
        es.update_logs.push(json!({
            "blockNumber": format!("0x{:x}", 12_200_060u64),
            "transactionHash": format!("0x{}", "ef".repeat(32)),
            "data": hex0x(&upd_data),
        }));
        let mut all = b.store().load().unwrap();
        all["send_backs"][0]["stage"] = json!("burned");
        all["send_backs"][0]["burn_block"] = json!(501);
        b.store().save(&all).unwrap();
    }
    let rec_st = ok(&b.send_back_status(sb_id.clone()));
    assert_eq!(rec_st["stage"], "recorded", "{rec_st}");

    // 1. Prove interruption:
    // Case 1a: receipt.bin already written before restart -> status moves to "proved" and send_back_prove does NOT spawn prover again!
    let sb_dir = dir.join("send-back").join(&sb_id);
    util::private_dir(&sb_dir).unwrap();
    util::write_private(&sb_dir.join("k"), b"0x11").unwrap();
    util::write_private(&sb_dir.join("receipt.bin"), b"receipt-bytes").unwrap();
    util::write_private(&sb_dir.join("journal.hex"), b"0xab").unwrap();
    drop(b);

    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let proved_st = ok(&b2.send_back_prove(sb_id.clone()));
    assert_eq!(proved_st["stage"], "proved", "{proved_st}");
    assert!(!sb_dir.join("k").exists(), "a secret file an older build left is deleted");

    // 2. Seal & release_code across restart (advance fake clock past random release delay):
    let clock = crate::retry::clock::FakeClock::new(util::now_ms());
    clock.advance_s(crate::delay::RELEASE_DELAY_MAX_S + 10);
    let seal_hex = hex0x(&[withdraw::SELECTOR.to_vec(), vec![0x55u8; 256]].concat());
    let sealed = ok(&b2.send_back_seal(sb_id.clone(), seal_hex));
    assert_eq!(sealed["stage"], "releasable");
    let rel_code_before = ok(&b2.send_back_release_code(sb_id.clone()))["release_code"].as_str().unwrap().to_owned();
    drop(b2);

    // Case 2a (release did NOT land on Ethereum yet): seal & exact release_code survive restart!
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    let st_rel = ok(&b3.send_back_status(sb_id.clone()));
    assert_eq!(st_rel["stage"], "releasable");
    assert_eq!(st_rel["seal"], true);
    let rel_code_after = ok(&b3.send_back_release_code(sb_id.clone()))["release_code"].as_str().unwrap().to_owned();
    assert_eq!(rel_code_after, rel_code_before);

    // 3. Settle interruption:
    // Case 3a (settle_id saved, release not landed yet): restart + send_back_settle does NOT call bridge_settle a second time!
    b3.test_receipt(&sb_id);
    let settled1 = ok(&b3.send_back_settle(sb_id.clone(), "{}".into()));
    assert_eq!(settled1["settle_id"], "settle-r7-1");
    assert_eq!(lez.0.lock().unwrap().settle_calls.len(), 1);
    drop(b3);

    let mut b4 = new_bridge(dir.clone());
    attach_mocks(&mut b4, &eth, &lez);
    let settled_again = ok(&b4.send_back_settle(sb_id.clone(), "{}".into()));
    assert_eq!(settled_again["settle_id"], "settle-r7-1");
    assert_eq!(lez.0.lock().unwrap().settle_calls.len(), 1, "saved settle_id prevents duplicate bridge_settle");

    // Case 3b (crash BEFORE settle_id was saved, while release ALREADY LANDED on Ethereum):
    // send_back_settle checks releaseNullifierSpent(nf) on Ethereum FIRST -> marks released, 0 new bridge_settle calls!
    {
        let mut all = b4.store().load().unwrap();
        all["send_backs"][0]["settle_id"] = Value::Null;
        all["send_backs"][0]["stage"] = json!("recorded");
        b4.store().save(&all).unwrap();
        let mut es = eth.0.lock().unwrap();
        es.release_nullifiers_spent.insert(release_nf, true);
        es.released_logs.push(json!({
            "blockNumber": format!("0x{:x}", 12_200_090u64),
            "transactionHash": format!("0x{}", "99".repeat(32)),
            "topics": [hex0x(&sendback::released_topic()), hex0x(&release_nf)],
            "data": "0x",
        }));
    }
    drop(b4);

    let mut b5 = new_bridge(dir.clone());
    attach_mocks(&mut b5, &eth, &lez);
    let after_landed = ok(&b5.send_back_settle(sb_id.clone(), json!({}).to_string()));
    assert_eq!(after_landed["stage"], "released", "{after_landed}");
    assert_eq!(after_landed["released_tx"], format!("0x{}", "99".repeat(32)));
    assert_eq!(lez.0.lock().unwrap().settle_calls.len(), 1, "must NEVER call bridge_settle when already released on Ethereum");
    assert!(err(&b5.send_back_prove(sb_id.clone())).contains("already released"));

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Operation 6: Recovery ──────────────────────────────────────────────────

#[test]
fn r7_recovery_restart_is_idempotent_and_preserves_found_deposits() {
    stand_in::reset();
    let dir = temp_dir("recover");
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();
    let pub_acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let acct_bytes = util::lez_account(pub_acct).unwrap();
    let written = format!("Public/{pub_acct}");
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": written, "account_kind": "public" }] }));
    setup_r7_app_secret();

    let denom = 10u128.pow(16);
    let ctx_hex = to_hex(&wallet::deposit_context(&cfg_id, &[0u8; 20], denom));
    let k0 = r7_app_secret_val(wallet::SCOPE_DEPOSIT, &ctx_hex, wallet::TAG_DEPOSIT, 0);
    let k1 = r7_app_secret_val(wallet::SCOPE_DEPOSIT, &ctx_hex, wallet::TAG_DEPOSIT, 1);
    let c0 = wallet::deposit_commitment(&k0, &acct_bytes, &[0u8; 20], denom, &cfg_id);
    let c1 = wallet::deposit_commitment(&k1, &acct_bytes, &[0u8; 20], denom, &cfg_id);
    let l0 = store::deposit_leaf(&cfg_id, &[0u8; 20], denom, &c0);
    let l1 = store::deposit_leaf(&cfg_id, &[0u8; 20], denom, &c1);
    let r0 = relayed::merkle_root(&l0, 0, &relayed::merkle_path(&[l0], 0));
    let r1 = relayed::merkle_root(&l1, 1, &relayed::merkle_path(&[l0, l1], 1));

    let eth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id,
        latest: 12_200_100,
        finalized: 12_200_050,
        deposit_logs: vec![
            encode_deposit_log(&dep.vault, &[0u8; 20], 0, &c0, 0, &r0, 12_200_010),
            encode_deposit_log(&dep.vault, &[0u8; 20], 0, &c1, 1, &r1, 12_200_020),
        ],
        token_decimals: 18,
        token_denoms: vec![denom, denom * 10, denom * 100],
        ..Default::default()
    })));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let lez = Arc::new(R7Lez(Mutex::new(R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        ..Default::default()
    })));
    lez.0.lock().unwrap().accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &encode_standin_config(&dep, 0), 100_000_000),
    );

    // Simulate interrupted recovery: only index 0 was written to positions.json before restart.
    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(dep.name.clone()));
    let first_run = ok(&b.recover(written.clone(), "5".into()));
    assert_eq!(first_run["found"].as_array().unwrap().len(), 2);
    // Drop second deposit to simulate crash mid-loop after writing only 1 of 2 deposits.
    {
        let mut all = b.store().load().unwrap();
        all["deposits"].as_array_mut().unwrap().truncate(1);
        b.store().save(&all).unwrap();
    }
    drop(b);

    // Restart and run recover again: recovers both without duplicating index 0!
    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    let second_run = ok(&b2.recover(written.clone(), "5".into()));
    assert_eq!(second_run["found"].as_array().unwrap().len(), 2);
    assert_eq!(b2.store().load().unwrap()["deposits"].as_array().unwrap().len(), 2, "recovery across restart must not duplicate deposits");

    // Run recover a third time after another restart: still exactly 2 deposits.
    drop(b2);
    let mut b3 = new_bridge(dir.clone());
    attach_mocks(&mut b3, &eth, &lez);
    ok(&b3.recover(written, "5".into()));
    assert_eq!(b3.store().load().unwrap()["deposits"].as_array().unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Operation 7: Ethereum and LEZ Admin Actions ────────────────────────────

#[derive(Default)]
struct AdminEthR7State {
    scheduled_eta: HashMap<[u8; 32], u64>,
    sched_logs: Vec<Value>,
    exec_logs: Vec<Value>,
    now_ts: u64,
}

#[derive(Clone)]
struct AdminEthR7 {
    admin: [u8; 20],
    freezer: [u8; 20],
    state: Arc<Mutex<AdminEthR7State>>,
}

impl eth::EthSource for AdminEthR7 {
    fn describe(&self) -> String { "r7-admin-eth".into() }
    fn call(&self, _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let sel = &data[..4];
        if sel == util::selector("admin()") { return Ok(word_address(&self.admin).to_vec()); }
        if sel == util::selector("freezer()") { return Ok(word_address(&self.freezer).to_vec()); }
        if sel == util::selector("feeRecipient()") { return Ok(word_address(&self.admin).to_vec()); }
        if sel == util::selector("pendingAdmin()") { return Ok(word_address(&[0u8; 20]).to_vec()); }
        if sel == util::selector("adminDelay()") { return Ok(word_u64(86_400).to_vec()); }
        if sel == util::selector("scheduledEta(bytes32)") {
            let id: [u8; 32] = data[4..36].try_into().unwrap();
            let eta = self.state.lock().unwrap().scheduled_eta.get(&id).copied().unwrap_or(0);
            return Ok(word_u64(eta).to_vec());
        }
        Err(format!("r7-admin-eth: unhandled {}", to_hex(sel)))
    }
    fn call_from(&self, _from: &[u8; 20], _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let sel = &data[..4];
        if sel == util::selector("schedule(uint8,bytes)") {
            // Check if already scheduled: compute id from (action, params).
            let action = data[4 + 31];
            let off = eth::Words(&data[4..]).u64(1).unwrap() as usize;
            let len = eth::Words(&data[4..]).u64(off / 32).unwrap() as usize;
            let params = &data[4 + off + 32..4 + off + 32 + len];
            let id = admin_eth::action_id(action, params);
            if self.state.lock().unwrap().scheduled_eta.get(&id).copied().unwrap_or(0) > 0 {
                let err_sel = to_hex(&util::selector("ActionAlreadyScheduled()"));
                return Err(format!("execution reverted: custom error 0x{err_sel}"));
            }
            return Ok(id.to_vec());
        }
        Ok(Vec::new())
    }
    fn block(&self, _tag: &str) -> Result<eth::BlockInfo, String> {
        Ok(eth::BlockInfo { number: 12_500_100, hash: format!("0x{}", "aa".repeat(32)), timestamp: self.state.lock().unwrap().now_ts })
    }
    fn block_by_hash(&self, _hash: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
    fn logs(&self, _address: &[u8; 20], topic: &[u8; 32], _from: u64, _to: u64) -> Result<Vec<Value>, String> {
        let s = self.state.lock().unwrap();
        if *topic == admin_eth::action_scheduled_topic() {
            return Ok(s.sched_logs.clone());
        }
        if *topic == admin_eth::action_executed_topic() {
            return Ok(s.exec_logs.clone());
        }
        Ok(Vec::new())
    }
    fn code_len(&self, _address: &[u8; 20]) -> Result<usize, String> { Ok(0) }
    fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
}

fn encode_action_log(topic0: [u8; 32], id: [u8; 32], action: u8, params: &[u8], eta: u64, block: u64, log_index: u64) -> Value {
    let mut data = Vec::new();
    data.extend_from_slice(&word_u64(64)); // offset of params
    data.extend_from_slice(&word_u64(eta));
    data.extend_from_slice(&word_u64(params.len() as u64));
    data.extend_from_slice(params);
    let pad = (32 - params.len() % 32) % 32;
    data.resize(data.len() + pad, 0);
    json!({
        "blockNumber": format!("0x{block:x}"),
        "logIndex": format!("0x{log_index:x}"),
        "transactionHash": format!("0x{:064x}", block),
        "topics": [hex0x(&topic0), hex0x(&id), hex0x(&word_u64(u64::from(action)))],
        "data": hex0x(&data),
    })
}

#[test]
fn r7_admin_ethereum_timelock_restart_landed_and_not_landed() {
    let dir = temp_dir("admin-eth");
    let state = Arc::new(Mutex::new(AdminEthR7State { now_ts: 1_800_000_000, ..Default::default() }));
    let eth = AdminEthR7 { admin: [0x11; 20], freezer: [0x22; 20], state: state.clone() };
    let action_json = json!({ "op": "eth_unfreeze_all", "deposits": true, "releases": false }).to_string();

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(eth.clone()));
    let plan = ok(&b.admin_eth_plan(action_json.clone()));
    assert_eq!(plan["kind"], "scheduled");
    let id = util::hex32(plan["action_id"].as_str().unwrap()).unwrap();
    let params = util::hex_bytes(plan["params"].as_str().unwrap()).unwrap();
    let eta = plan["eta"].as_u64().unwrap();
    drop(b);

    // Case A (restart, schedule did NOT land on Ethereum): pending is empty, plan offers schedule cleanly.
    let mut b2 = new_bridge(dir.clone());
    b2.eth_override = Some(Box::new(eth.clone()));
    let pend_a = ok(&b2.admin_eth_pending());
    assert_eq!(pend_a["actions"].as_array().unwrap().len(), 0);
    let plan_a = ok(&b2.admin_eth_plan(action_json.clone()));
    assert_eq!(plan_a["steps"][0]["step"], "schedule");
    drop(b2);

    // Case B (restart, schedule LANDED on Ethereum and wait elapsed): pending shows "ready" with
    // execute & cancel steps, AND admin_eth_plan refuses duplicate schedule (ActionAlreadyScheduled)!
    {
        let mut s = state.lock().unwrap();
        s.scheduled_eta.insert(id, eta);
        s.sched_logs.push(encode_action_log(admin_eth::action_scheduled_topic(), id, 1, &params, eta, 12_500_050, 0));
        s.now_ts = eta + 60;
    }
    let mut b3 = new_bridge(dir.clone());
    b3.eth_override = Some(Box::new(eth.clone()));
    let pend_b = ok(&b3.admin_eth_pending());
    assert_eq!(pend_b["actions"][0]["state"], "ready", "{pend_b}");
    assert!(pend_b["actions"][0]["execute_step"].is_object());
    let e_dup = err(&b3.admin_eth_plan(action_json.clone()));
    assert!(e_dup.to_lowercase().contains("scheduled"), "duplicate schedule must be refused: {e_dup}");
    drop(b3);

    // Case C (restart, execute LANDED on Ethereum): pending shows "executed" with no execute step offered.
    {
        let mut s = state.lock().unwrap();
        s.scheduled_eta.insert(id, 0);
        s.exec_logs.push(encode_action_log(admin_eth::action_executed_topic(), id, 1, &params, eta, 12_500_090, 0));
    }
    let mut b4 = new_bridge(dir.clone());
    b4.eth_override = Some(Box::new(eth));
    let pend_c = ok(&b4.admin_eth_pending());
    assert_eq!(pend_c["actions"][0]["state"], "executed", "{pend_c}");
    assert!(pend_c["actions"][0]["execute_step"].is_null());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r7_admin_lez_job_restart_landed_and_unwatched_unknown() {
    let dir = temp_dir("admin-lez");
    let dep = config::builtin("bridge-test-network-v5").unwrap();
    let jdir = jobs::jobs_dir(&dir);
    util::private_dir(&jdir).unwrap();

    // Job 1: unwatched LEZ freeze job whose log says applied in block 5200.
    util::write_private(
        &jdir.join("admin-freeze-1000.json"),
        json!({
            "id": "admin-freeze-1000", "kind": "admin-freeze", "subject": "freeze", "state": "running",
            "phase": "submit", "phases": [{ "phase": "fetch", "at": 1000 }], "started": 1000,
            "finished": null, "paused_ms": 0, "paused_since": null, "pid": 999_999_995u64, "pgid": 999_999_995u64,
            "step": 0, "steps": 1, "dry_run": false, "guarded": false, "prove_estimate_s": 0,
            "peak_estimate_mb": 0, "peak_rss_mb": 0, "exit": null, "error": null, "result": null,
            "cancel_requested": false, "meta": {}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    util::write_private(&jdir.join("admin-freeze-1000.log"), b"applied in block 5200\n").unwrap();

    // Job 2: unwatched LEZ fund_float job (non-idempotent!) whose process vanished mid-submit.
    util::write_private(
        &jdir.join("admin-fund-float-2000.json"),
        json!({
            "id": "admin-fund-float-2000", "kind": "admin-fund-float", "subject": "fund_float", "state": "running",
            "phase": "submit", "phases": [{ "phase": "fetch", "at": 2000 }], "started": 2000,
            "finished": null, "paused_ms": 0, "paused_since": null, "pid": 999_999_996u64, "pgid": 999_999_996u64,
            "step": 0, "steps": 1, "dry_run": false, "guarded": false, "prove_estimate_s": 0,
            "peak_estimate_mb": 0, "peak_rss_mb": 0, "exit": null, "error": null, "result": null,
            "cancel_requested": false, "meta": {}
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    util::write_private(&jdir.join("admin-fund-float-2000.log"), b"submitting transaction\n").unwrap();

    let eth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: dep.chain_id,
        vault: dep.vault,
        cfg_id: util::hex32(&dep.cfg_id).unwrap(),
        latest: 12_200_100,
        finalized: 12_200_050,
        token_decimals: 18,
        token_denoms: vec![10u128.pow(16), 10u128.pow(17), 10u128.pow(18)],
        ..Default::default()
    })));
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let mut cfg_bytes = encode_standin_config(&dep, 0);
    // Flip mint_frozen = true (offset: 32 cfg_id + 20 vault + 8 chain + 32 lez_chain + 32 zone + 32 tp + 32 admin + 1 none + 32 freezer + 32 attestor = 253).
    cfg_bytes[253] = 1;
    let lez = Arc::new(R7Lez(Mutex::new(R7LezState {
        relay_bridge: dep.bridge_program.clone(),
        ..Default::default()
    })));
    lez.0.lock().unwrap().accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&dep.bridge_program, &cfg_bytes, 100_000_000),
    );

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    ok(&b.use_deployment(dep.name.clone()));
    let j_freeze = ok(&b.job("admin-freeze-1000".into()));
    assert_eq!((j_freeze["state"].as_str(), j_freeze["result"]["block"].as_u64()), (Some("done"), Some(5200)));
    let j_float = ok(&b.job("admin-fund-float-2000".into()));
    assert_eq!(j_float["state"], "unknown");
    assert!(j_float["note"].as_str().unwrap().contains("check your holdings"));
    let st = ok(&b.admin_status());
    assert_eq!(st["lez"]["mint_frozen"], true, "admin_status reflects live Logos chain state after restart");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r34_item9_r7_restart_paths_normal_delay_past_ready_at() {
    stand_in::reset();
    let clock = crate::retry::clock::FakeClock::new(1_750_100_000_000);

    // 1. Names Wallet private claim across mid-propose restart with delay ON (NO claim_early!).
    let (dir, dep, claimer_str, _secret, _commitment, eth, lez) = setup_v8_claim_world("r34-r7-priv-norm");
    let dep_id = {
        let b0 = new_bridge(dir.clone());
        b0.store().load().unwrap()["deposits"][0]["id"].as_str().unwrap().to_owned()
    };
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer_str}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));
    stand_in::answer("request_status", json!({ "request": "req-r34-norm", "state": "running", "phase": "prove" }));

    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    let plan = ok(&b.claim_plan(dep_id.clone()));
    let ready_at = plan["claim_after"].as_u64().expect("claim_after drawn");
    assert!(err(&b.claim(dep_id.clone(), "{}".into())).contains("random privacy delay"));

    // Advance FakeClock past ready_at -> normal path without claim_early hits mid-propose timeout, restarts, and resends cleanly!
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    stand_in::script("propose_private_call", vec![stand_in::transport_err("timed out")]);
    let e_unc = err(&b.claim(dep_id.clone(), "{}".into()));
    assert!(e_unc.contains("doesn't propose it again"), "{e_unc}");
    drop(b);

    let mut b2 = new_bridge(dir.clone());
    attach_mocks(&mut b2, &eth, &lez);
    // Restarted before confirming: still returns Round 28 uncertain message without proposing.
    assert!(err(&b2.claim(dep_id.clone(), "{}".into())).contains("doesn't propose it again"));
    stand_in::answer("propose_private_call", json!({ "request": "req-r34-norm", "state": "pending", "check": "ready" }));
    let j = ok(&b2.claim(dep_id.clone(), json!({ "after_uncertain": true }).to_string()));
    assert_eq!(j["state"], "running", "{j}");
    assert!(b2.store().deposit(&dep_id).unwrap()["claim_early"].is_null());
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Relayed claim restart during approve with delay ON (NO claim_early!) and FakeClock past ready_at!
    stand_in::reset();
    let w = setup_relayed_r7_world("r34-r7-rel-norm");
    let written = format!("Public/{}", w.acct);
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": written, "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": R7_CHANNEL } }));
    {
        let b0 = new_bridge(w.dir.clone());
        let mut st = b0.wstate().unwrap();
        st["relay_declared"] = json!({ "programs": [w.dep.bridge_program, w.dep.token_program], "request": null, "proven": true });
        b0.put_wstate(&st).unwrap();
    }
    stand_in::answer("propose_relayed_call", json!({ "request": "rel-r34-norm", "state": "pending" }));
    stand_in::answer("request_status", json!({ "request": "rel-r34-norm", "state": "pending" }));

    let mut br = new_bridge(w.dir.clone());
    attach_mocks(&mut br, &w.eth, &w.lez);
    let chk = ok(&br.relayed_claim_check(w.claim_text.clone()));
    let cid = chk["id"].as_str().unwrap().to_owned();
    let rel_ready = chk["claim_after"].as_u64().expect("relayed claim_after drawn");
    assert!(err(&br.relayed_claim(cid.clone(), "{}".into())).contains("random privacy delay"));

    clock.advance_s(rel_ready.saturating_sub(crate::delay::now_s()) + 1);
    let rjob = ok(&br.relayed_claim(cid.clone(), "{}".into()));
    let rjid = rjob["id"].as_str().unwrap().to_owned();
    assert_eq!(rjob["phase"], "approve");
    drop(br);

    // After restart, relayed_claim returns the running job without proposing again and with no override recorded.
    let mut br2 = new_bridge(w.dir.clone());
    attach_mocks(&mut br2, &w.eth, &w.lez);
    let same = ok(&br2.relayed_claim(cid, "{}".into()));
    assert_eq!(same["id"], rjid);
    assert_eq!(stand_in::count("propose_relayed_call"), 1);
    let _ = std::fs::remove_dir_all(&w.dir);
}

#[test]
fn r39_item2_burn_and_redeem_timeout_text_says_reject_not_approve() {
    // 1. Send-back burn proposal timeout (propose_relayed_call NoAnswer):
    //    must tell the user to reject it in the Names app and start a new send-back, never "approve".
    stand_in::reset();
    let (dir, dep, _pub_acct, written, eth, lez) = setup_sendback_r7_world("r39-sb-timeout");
    let wd_code = withdraw::WithdrawTo {
        chain_id: dep.chain_id,
        vault: dep.vault,
        recipient: [0xab; 20],
        fee_choice: 0,
    }
    .encode();
    let mut b = new_bridge(dir.clone());
    attach_mocks(&mut b, &eth, &lez);
    let planned = ok(&b.send_back_plan("ETH".into(), "0".into(), written, wd_code));
    let sb_id = planned["id"].as_str().unwrap().to_owned();
    stand_in::handle("propose_relayed_call", |_| Value::from(stand_in::NO_ANSWER));
    let e_burn = err(&b.send_back_burn(sb_id, "{}".into()));
    assert!(
        e_burn.contains("reject it in the Names app, then start a new send-back."),
        "send_back_burn timeout must tell user to reject and start a new send-back: {e_burn}"
    );
    assert!(
        !e_burn.to_ascii_lowercase().contains("approve"),
        "send_back_burn timeout must never say approve: {e_burn}"
    );
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Redeem piece burn proposal timeout (propose_private_call NoAnswer):
    //    must tell the user to reject it in the Names app and make a new plan, never "approve".
    stand_in::reset();
    let rdir = temp_dir("r39-redeem-timeout");
    let rdep = config::builtin("bridge-test-network-v5").unwrap();
    let priv_acct = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let eth_to = "0x00000000000000000000000000000000000000be";
    stand_in::answer(
        "granted_accounts",
        json!({ "connected": true, "accounts": [{ "account": format!("Private/{priv_acct}"), "account_kind": "private" }] }),
    );
    stand_in::answer("token_sources", json!([{ "token_program": rdep.token_program }]));
    setup_r7_app_secret();
    let reth = R7Eth(Arc::new(Mutex::new(R7EthState {
        chain_id: rdep.chain_id,
        vault: rdep.vault,
        cfg_id: util::hex32(&rdep.cfg_id).unwrap(),
        latest: 12_200_100,
        finalized: 12_200_050,
        token_decimals: 6,
        token_denoms: vec![100_000_000, 1_000_000_000, 10_000_000_000],
        release_image_id: [0x33; 32],
        verifier_addr: [0x44; 20],
        ..Default::default()
    })));
    let bp = util::lez_account(&rdep.bridge_program).unwrap();
    let genesis = rdep.bridge["genesis_lez_block"].as_u64().unwrap_or(1);
    let mut lez_state = R7LezState {
        relay_bridge: rdep.bridge_program.clone(),
        tip: genesis + 10,
        ..Default::default()
    };
    lez_state.accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        r7_config_account(&rdep.bridge_program, &encode_standin_config(&rdep, 0), 100_000_000),
    );
    let rlez = Arc::new(R7Lez(Mutex::new(lez_state)));
    let mut rb = new_bridge(rdir.clone());
    attach_mocks(&mut rb, &reth, &rlez);
    ok(&rb.use_deployment(rdep.name.clone()));
    let plan = ok(&rb.plan_redeem("dUSDC".into(), "100".into(), eth_to.into(), "0".into()));
    let pid = plan["id"].as_str().unwrap().to_owned();
    stand_in::handle("propose_private_call", |_| Value::from(stand_in::NO_ANSWER));
    let e_redeem = err(&rb.redeem(pid, json!({ "confirm_weaker": true }).to_string()));
    assert!(
        e_redeem.contains("reject it in the Names app"),
        "redeem timeout must tell user to reject in Names app: {e_redeem}"
    );
    assert!(
        !e_redeem.to_ascii_lowercase().contains("approve"),
        "redeem timeout must never say approve: {e_redeem}"
    );
    let _ = std::fs::remove_dir_all(&rdir);
}
