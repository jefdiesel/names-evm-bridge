// SPDX-License-Identifier: MIT OR Apache-2.0
//! The module against a stand-in chain (the public demo chain's real store bytes, a config and an
//! anchor record encoded as the program does), a stand-in beacon module, and a stand-in CLI.

use super::*;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

thread_local! {
    pub static STAND_IN_BEACON_MODULE: RefCell<Option<Value>> = const { RefCell::new(None) };
}

struct Chain(HashMap<String, (String, Vec<u8>)>);

impl LezRpc for Chain {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        assert_eq!(method, "getAccount");
        let id = params[0].as_str().unwrap();
        Ok(match self.0.get(id) {
            Some((prog, b)) => json!({"data": {"actor_states": {prog: b}}}),
            None => json!({"data": {"actor_states": {}}}),
        })
    }
}

fn unhex(s: &str) -> Vec<u8> {
    let t = s.trim_start_matches("0x");
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).unwrap()).collect()
}

/// An `InstanceConfig` as Borsh (Sepolia's values; the real instance's config is not in the saved
/// answers, so the instance id is recomputed for this one).
fn config_bytes() -> Vec<u8> {
    let mut b = 11_155_111u64.to_le_bytes().to_vec();
    b.extend(unhex("d8ea171f3c94aea21ebc42a1ed61052acf3f9209c00e4efbaaddac09ed9b8078"));
    b.extend(1_655_733_600u64.to_le_bytes());
    b.extend(12u64.to_le_bytes());
    for (e, v) in [(0u64, "90000069"), (50, "90000070"), (100, "90000071"), (56_832, "90000072"), (132_608, "90000073"), (222_464, "90000074"), (272_640, "90000075"), (353_024, "90000076")] {
        b.extend(e.to_le_bytes());
        b.extend(unhex(v));
    }
    b.extend([0x42; 32]);
    b.extend(342u16.to_le_bytes());
    b.extend([0u8; 32]);
    b
}

/// A client on the stand-in chain: the real handoff store's bytes at the store PDA of a program
/// and of the instance id its config hashes to (the store's own instance field is then another
/// id, so `head` reports it as read).
fn client(name: &str) -> (LightClient, [u8; 32], [u8; 32], Vec<u8>) {
    let stores: Value = serde_json::from_str(include_str!("../testdata/stores.json")).unwrap();
    let store = unhex(stores["stores"][1]["state_hex"].as_str().unwrap());
    let program = chain::account_id(stores["stores"][1]["program"].as_str().unwrap()).unwrap();
    let cfg = config_bytes();
    let instance = chain::instance_id(&program, &cfg);
    let p58 = chain::b58(&program);
    let mut m = HashMap::new();
    m.insert(chain::b58(&chain::config_address(&program, &instance)), (p58.clone(), cfg));
    m.insert(chain::b58(&chain::store_address(&program, &instance)), (p58.clone(), store.clone()));
    // an anchor record for the store's execution block hash (AnchorRecord, Borsh: Anchor::BlockHash is variant 0)
    let bh: [u8; 32] = store[32 + 8 + 8 + 8 + 96 + 32..32 + 8 + 8 + 8 + 96 + 32 + 32].try_into().unwrap();
    let mut rec = instance.to_vec();
    rec.extend(11_155_111u64.to_le_bytes());
    rec.push(0);
    rec.extend(bh);
    rec.extend(11_609_568u64.to_le_bytes());
    rec.extend([7u8; 32]);
    rec.push(0);
    m.insert(chain::b58(&chain::anchor_address(&program, &instance, 1, &bh)), (p58, rec));
    let dir = std::env::temp_dir().join(format!("lezlc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut c = LightClient::at(dir);
    c.rpc = Some(std::sync::Arc::new(Chain(m)));
    c.sync_reads = true;
    c.settings["program"] = chain::b58(&program).into();
    c.settings["instance"] = chain::hex0x(&instance).into();
    c.settings["eth_source"] = "logos_module".into();
    (c, program, instance, bh.to_vec())
}

fn ok(text: String) -> Value {
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["success"], true, "{v}");
    v["value"].clone()
}

fn err(text: String) -> String {
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["success"], false, "{v}");
    v["error"].as_str().unwrap().to_owned()
}

#[test]
fn store_addresses_and_bytes_match_the_public_chain() {
    let v: Value = serde_json::from_str(include_str!("../testdata/stores.json")).unwrap();
    for s in v["stores"].as_array().unwrap() {
        let p = chain::account_id(s["program"].as_str().unwrap()).unwrap();
        let i = chain::word(s["instance"].as_str().unwrap()).unwrap();
        assert_eq!(chain::b58(&chain::store_address(&p, &i)), s["store"].as_str().unwrap());
        let j = chain::store_json(&unhex(s["state_hex"].as_str().unwrap())).unwrap();
        assert_eq!(j["instance"], s["instance"]);
        assert_eq!(j["chain_id"], 11_155_111);
    }
}

#[test]
fn instance_reads_the_checkpoint_and_chain_and_checks_the_id() {
    let (mut c, _, _, _) = client("instance");
    let v = ok(c.instance());
    assert_eq!(v["chain_id"], 11_155_111);
    assert_eq!(v["checkpoint"], format!("0x{}", "42".repeat(32)));
    assert_eq!(v["min_participants"], 342);
    assert_eq!(v["forks"][7]["name"], "gloas");
    assert_eq!(v["forks"][7]["epoch"], 353_024);
    assert_eq!(v["ws_epochs"], 1348);
    assert_eq!(v["instance_id_checked"], true);
    // another instance id: no config there
    c.settings["instance"] = format!("0x{}", "11".repeat(32)).into();
    assert!(err(c.instance()).contains("no instance"));
}

#[test]
fn head_reports_the_verified_head_and_the_lag_through_the_beacon_module() {
    let (mut c, _, _, _) = client("head");
    let body = json!({"data": {"signature_slot": "11609700", "finalized_header": {"beacon": {"slot": "11609632"}}}}).to_string();
    STAND_IN_BEACON_MODULE.with(|s| *s.borrow_mut() = Some(Value::String(json!({"ok": true, "provider": "p", "body": body}).to_string())));
    let v = ok(c.head());
    assert_eq!(v["slot"], 11_602_592);
    assert_eq!(v["period"], 11_602_592 / 8192);
    assert_eq!(v["block_number"], Value::Null, "Gloas: the light-client header has no block number");
    assert_eq!(v["ethereum"]["lag_slots"], 11_609_632 - 11_602_592);
    assert_eq!(v["ethereum"]["source"], "beacon_api_module");
    assert_eq!(v["ws_deadline"], 1_655_733_600 + (11_602_592 + 1348 * 32) * 12);
    // logos_module required and absent: the head still answers, the Ethereum side says why
    STAND_IN_BEACON_MODULE.with(|s| *s.borrow_mut() = None);
    let v = ok(c.head());
    assert!(v["ethereum"]["error"].as_str().unwrap().contains("beacon_api_module"));
    assert_eq!(v["ethereum"]["lag_unknown"], true);
}

#[test]
fn is_recorded_answers_recorded_or_unknown_never_not_final() {
    let (mut c, _, _, bh) = client("anchor");
    let v = ok(c.is_recorded(chain::hex0x(&bh), String::new()));
    assert_eq!(v["answer"], "recorded");
    assert_eq!(v["record"]["beacon_slot"], 11_609_568);
    assert_eq!(v["record"]["kind"], "block_hash");
    let v = ok(c.is_recorded(format!("0x{}", "ab".repeat(32)), "block_hash".into()));
    assert_eq!(v["answer"], "unknown");
    assert!(v["note"].as_str().unwrap().contains("can be final without being recorded"));
    assert!(err(c.is_recorded("0x12".into(), String::new())).contains("32 bytes"));
    assert!(err(c.is_recorded(chain::hex0x(&bh), "slot".into())).contains("block_hash or state_root"));
}

#[test]
fn follower_status_from_its_file_and_loopback_only() {
    let (mut c, _, _, _) = client("follower");
    assert!(err(c.follower()).contains("no follower set"));
    std::fs::create_dir_all(&c.dir).unwrap();
    let f = c.dir.join("status.json");
    let now = now_ms();
    std::fs::write(&f, json!({"about": "lc-follower status (RFP-021 update-submitting component)", "state": "following", "lag_slots": 160, "heartbeat_ms": now - 5_000, "fixed": {"poll_s": 60, "pid": std::process::id()}}).to_string()).unwrap();
    ok(c.set_follower(f.display().to_string()));
    let v = ok(c.follower());
    assert_eq!((v["state"].as_str(), v["alive"].as_bool(), v["verdict"].as_str()), (Some("following"), Some(true), Some("running")));
    // review finding 8: a follower that stopped beating reads as stale, not as "following"
    std::fs::write(&f, json!({"about": "lc-follower status", "state": "following", "heartbeat_ms": now - 600_000, "fixed": {"poll_s": 60, "pid": std::process::id()}}).to_string()).unwrap();
    let v = ok(c.follower());
    assert_eq!(v["alive"], false);
    assert!(v["verdict"].as_str().unwrap().starts_with("stale"));
    // only an lc-follower status document, and nothing that stops the module
    for bad in ["[]", "5", "\"x\"", "{\"state\": \"following\"}"] {
        std::fs::write(&f, bad).unwrap();
        assert!(err(c.follower()).contains("not an lc-follower status document"), "{bad}");
    }
    for url in ["http://example.org/status", "http://127.0.0.1:1@example.org/status", "https://127.0.0.1:3532/status", "file:///etc/passwd"] {
        ok(c.set_follower(url.into()));
        let e = err(c.follower());
        assert!(e.contains("loopback only") || e.contains("status.json path"), "{url}: {e}");
    }
}

/// A stand-in `lez-bridge`: prints its argv and the lines the real CLI prints for each command
/// (`lez-bridge/cli/src/attest.rs`, branch lc-daemon). `$STANDIN_UNRECORDED` makes the CLI's own
/// anchor lookup answer "not recorded".
fn stand_in_cli(dir: &Path) -> String {
    let p = dir.join("lez-bridge");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        &p,
        r#"#!/bin/sh
echo "argv: $*"
echo "wallet: $LEE_WALLET_HOME_DIR seq: $LEZ_BRIDGE_SEQUENCER beacon: $LEZ_BRIDGE_BEACON eth: $LEZ_BRIDGE_ATTEST_ETH_RPC"
case "$*" in *prove-*)
  echo 'statement verified natively: contract 0x01 slot 0x02 value 0x03 (8 account + 3 storage nodes)'
  echo 'STATEMENT_ID=0xabc'
  if [ -f "$TMPDIR/unrecorded" ]; then echo 'ANCHOR_RECORDED=false'; else echo 'ANCHOR_RECORDED=true beacon_slot=11609568'; fi
  case "$*" in *--fetch-only*) exit 0 ;; esac
  if [ -f "$TMPDIR/unrecorded" ]; then echo 'Error: RFP021-E01 header not finalized: the instance has not finalized block hash 0x.. (yet): nothing sent'; exit 1; fi
  echo 'anchor recorded by the instance at beacon slot 11609568'
  echo 'tx 47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4'; echo 'applied in block 23300'; exit 0 ;;
esac
case "$*" in
*--dry-run*) echo 'verified natively (the program'"'"'s own code); the store advances to:'; echo 'dry run: simulated in 1.0s; nothing proven or sent' ;;
*) echo 'tx 47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4'; echo 'applied in block 23263' ;;
esac
"#,
    )
    .unwrap();
    std::process::Command::new("chmod").arg("755").arg(&p).status().unwrap();
    p.display().to_string()
}

fn wait(c: &mut LightClient, job: &Value) -> Value {
    let id = job["job"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        let v = ok(c.job(id.clone()));
        if v["state"] == "done" {
            return v;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("job {id} did not end");
}

#[test]
fn submit_update_is_a_dry_run_unless_confirmed_and_holds_no_key() {
    let (mut c, _, _, _) = client("submit");
    assert!(err(c.submit_update("finality".into(), "true".into())).contains("no CLI set"));
    let cli = stand_in_cli(&c.dir.join("bin"));
    assert!(err(c.set_cli(cli.clone(), "/w".into(), "Public/not-base58!".into(), String::new())).contains("not-base58"));
    ok(c.set_cli(cli, "/w".into(), "Public/9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR".into(), String::new()));
    let j = ok(c.submit_update("finality".into(), String::new()));
    assert_eq!(j["sends"], false);
    let v = wait(&mut c, &j);
    assert_eq!((v["dry_run"].as_bool(), v["checked_natively"].as_bool(), v["exit"].as_i64()), (Some(true), Some(true), Some(0)));
    assert!(v["tail"].as_str().unwrap().contains("argv: --dry-run attest update-public"));
    let j = ok(c.submit_update("period".into(), "true".into()));
    let v = wait(&mut c, &j);
    assert_eq!(v["applied_block"], 23263);
    let log = std::fs::read_to_string(c.dir.join("jobs").join(format!("{}.log", j["job"].as_str().unwrap()))).unwrap();
    assert!(log.contains("--kind period --committees") && log.contains("--step both") && !log.contains("--dry-run"));
    assert!(log.contains(&format!("wallet: /w seq: {DEFAULT_SEQUENCER}")), "the CLI gets the wallet folder and the endpoint through its environment");
    assert!(err(c.submit_update("bootstrap".into(), String::new())).contains("finality or period"));
    assert!(err(c.job("../x".into())).contains("not a job id"));
}

#[test]
fn attest_storage_verifies_natively_without_confirm_and_reports_codes() {
    let (mut c, _, _, bh) = client("attest");
    let cli = stand_in_cli(&c.dir.join("bin"));
    ok(c.set_cli(cli, "/w".into(), "9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR".into(), String::new()));
    assert!(err(c.attest_storage("{}".into(), String::new())).contains("no probe"));
    let cli = c.settings["cli"]["program"].as_str().unwrap().to_owned();
    ok(c.set_cli(cli, "/w".into(), "9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR".into(), "GGo5C4hf4kMF2198SqWka6BRgUCL1LDNASJaBADFnxtT".into()));
    // no anchor given: the module pins the store's latest block hash, which the instance recorded
    let req = json!({"eth_rpc": "https://rpc.example", "contract": "0x95cea20e75d3B352B49d13cb0cDdC268a14C427e", "mapping_slot": 83, "key": "0xd4", "eq": "0x1"}).to_string();
    let j = ok(c.attest_storage(req.clone(), String::new()));
    let v = wait(&mut c, &j);
    assert_eq!(v["statement_id"], "0xabc");
    assert_eq!((v["checked_natively"].as_bool(), v["anchor_recorded"].as_bool(), v["verified"].as_bool()), (Some(true), Some(true), Some(true)));
    assert_eq!(v["anchor"], chain::hex0x(&bh));
    assert!(v["tail"].as_str().unwrap().contains(&format!("--anchor-block-hash {} --fetch-only", chain::hex0x(&bh))));
    // confirmed: an attestation applied, with its statement id (the disputed U1 "producing" case)
    let j = ok(c.attest_storage(req.clone(), "true".into()));
    let v = wait(&mut c, &j);
    assert_eq!((v["applied_block"].as_u64(), v["statement_id"].as_str(), v["exit"].as_i64()), (Some(23300), Some("0xabc"), Some(0)));
    assert!(!v["tail"].as_str().unwrap().contains("--fetch-only"));
    // the CLI's own anchor lookup disagrees: never "verified"
    std::fs::create_dir_all(c.dir.join("tmp")).unwrap();
    std::fs::write(c.dir.join("tmp/unrecorded"), "").unwrap();
    let j = ok(c.attest_storage(req, String::new()));
    let v = wait(&mut c, &j);
    assert_eq!((v["anchor_recorded"].as_bool(), v["verified"].as_bool()), (Some(false), Some(false)));
    assert!(err(c.attest_storage(json!({"eth_rpc": "https://x", "contract": "0x12"}).to_string(), String::new())).contains("contract"));
    assert!(err(c.attest_storage(json!({"eth_rpc": "https://x", "contract": "0x95cea20e75d3B352B49d13cb0cDdC268a14C427e"}).to_string(), String::new())).contains("slot"));
    assert!(err(c.attest_storage(json!({"eth_rpc": "file:///etc", "contract": "0x95cea20e75d3B352B49d13cb0cDdC268a14C427e", "slot": "0x0"}).to_string(), String::new())).contains("http"));
}

/// Finding 1 of the 2026-11-19 review: a block the instance never recorded is refused with the
/// program's code before any check runs, for every kind of statement, confirmed or not.
#[test]
fn a_statement_against_an_unrecorded_anchor_is_refused_with_e01() {
    let (mut c, _, _, _) = client("unrecorded");
    let cli = stand_in_cli(&c.dir.join("bin"));
    ok(c.set_cli(cli, "/w".into(), "9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR".into(), "GGo5C4hf4kMF2198SqWka6BRgUCL1LDNASJaBADFnxtT".into()));
    let h = format!("0x{}", "ab".repeat(32));
    for confirm in ["", "true"] {
        let e = err(c.attest_log(json!({"eth_rpc": "https://rpc.example", "anchor_block_hash": h, "tx_index": 1, "log_index": 0}).to_string(), confirm.into()));
        assert!(e.starts_with("RFP021-E01 header not finalized"), "{e}");
        let e = err(c.attest_account(json!({"eth_rpc": "https://rpc.example", "address": "0x8C8b2664De28e5287158db4DB65D448638871b74", "field": "balance", "anchor_block_hash": h}).to_string(), confirm.into()));
        assert!(e.starts_with("RFP021-E01"), "{e}");
        let e = err(c.attest_storage(json!({"eth_rpc": "https://rpc.example", "contract": "0x95cea20e75d3B352B49d13cb0cDdC268a14C427e", "slot": "0x0", "anchor_block_hash": h}).to_string(), confirm.into()));
        assert!(e.starts_with("RFP021-E01"), "{e}");
    }
    assert!(std::fs::read_dir(c.dir.join("jobs")).map_or(true, |d| d.count() == 0), "no job was started");
}

#[test]
fn settings_persist_and_config_reports_the_build() {
    let (mut c, _, _, _) = client("settings");
    ok(c.set_sequencer("http://127.0.0.1:3530".into()));
    ok(c.set_eth_source("rpc".into(), "https://beacon.example".into()));
    assert!(err(c.set_eth_source("magic".into(), String::new())).contains("auto"));
    let again = LightClient::at(c.dir.clone());
    assert_eq!(again.settings["sequencer"], "http://127.0.0.1:3530");
    assert_eq!(again.settings["beacon"], "https://beacon.example");
    let v = ok(c.config());
    assert_eq!(v["module_version"], MODULE_VERSION);
    assert!(v["features"].as_array().unwrap().iter().any(|f| f == "submit_update"));
    assert!(v["scaffold"].as_str().unwrap().starts_with("lez-light-client-scaffold-try-lock="));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(c.dir.join("settings.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn no_method_or_parameter_is_a_cpp_keyword() {
    const KEYWORDS: &[&str] = &[
        "alignas", "alignof", "and", "and_eq", "asm", "auto", "bitand", "bitor", "bool", "break", "case", "catch", "char", "class", "compl", "concept", "const",
        "consteval", "constexpr", "constinit", "const_cast", "continue", "co_await", "co_return", "co_yield", "decltype", "default", "delete", "do", "double",
        "dynamic_cast", "else", "enum", "explicit", "export", "extern", "false", "float", "for", "friend", "goto", "if", "import", "inline", "int", "long", "module",
        "mutable", "namespace", "new", "noexcept", "not", "not_eq", "nullptr", "operator", "or", "or_eq", "private", "protected", "public", "register",
        "reinterpret_cast", "requires", "return", "short", "signed", "sizeof", "static", "static_assert", "static_cast", "struct", "switch", "template", "this",
        "thread_local", "throw", "true", "try", "typedef", "typeid", "typename", "union", "unsigned", "using", "virtual", "void", "volatile", "wchar_t", "while",
        "xor", "xor_eq", "signals", "slots", "emit",
    ];
    // The contract (lez_light_client.lidl): every method and event, each parameter a tstr.
    let lidl = include_str!("../lez_light_client.lidl");
    let mut names = 0;
    for line in lidl.lines().map(str::trim).filter(|l| l.starts_with("method ") || l.starts_with("event ")) {
        let line = line.split_once(' ').unwrap().1;
        let name = &line[..line.find('(').unwrap()];
        assert!(!KEYWORDS.contains(&name), "{name} is a C++ keyword");
        let params = &line[line.find('(').unwrap() + 1..line.find(')').unwrap()];
        for p in params.split(',').map(str::trim).filter(|p| p.contains(':')) {
            let (pname, ty) = p.split_once(':').unwrap();
            assert!(!KEYWORDS.contains(&pname.trim()), "{name}: parameter {pname} is a C++ keyword");
            assert_eq!(ty.trim(), "tstr", "{name}: every parameter is a tstr ({p})");
        }
        names += 1;
    }
    assert_eq!(names, 26, "found {names} methods and events");
}

#[test]
fn account_and_log_attestations_and_the_follower_as_a_job() {
    let (mut c, _, _, _) = client("other");
    let cli = stand_in_cli(&c.dir.join("bin"));
    ok(c.set_cli(cli.clone(), "/w".into(), "9Wb7sBxsHBV1RPhHj4qPhQaRaiNn72L7EFjAsQdmuhNR".into(), "GGo5C4hf4kMF2198SqWka6BRgUCL1LDNASJaBADFnxtT".into()));
    let j = ok(c.attest_account(json!({"eth_rpc": "https://rpc.example", "address": "0x8C8b2664De28e5287158db4DB65D448638871b74", "field": "balance"}).to_string(), String::new()));
    let v = wait(&mut c, &j);
    assert!(v["tail"].as_str().unwrap().contains("prove-account") && v["tail"].as_str().unwrap().contains("--field balance") && v["tail"].as_str().unwrap().contains("--fetch-only"));
    assert!(err(c.attest_account(json!({"eth_rpc": "https://x", "address": "0x8C8b2664De28e5287158db4DB65D448638871b74", "field": "code"}).to_string(), String::new())).contains("field"));
    let bh0 = c.reader().head_v().unwrap()["block_hash"].as_str().unwrap().to_owned();
    let j = ok(c.attest_log(json!({"eth_rpc": "https://rpc.example", "anchor_block_hash": bh0, "tx_index": 4, "log_index": 0}).to_string(), String::new()));
    let v = wait(&mut c, &j);
    assert!(v["tail"].as_str().unwrap().contains("prove-log") && v["tail"].as_str().unwrap().contains("--tx-index 4 --log-index 0"));
    assert!(err(c.attest_log(json!({"eth_rpc": "https://x", "tx_index": 1, "log_index": 0}).to_string(), String::new())).contains("anchor_block_hash"));
    // confirmed account and log attestations reach the chain (no --fetch-only) and apply
    let bh = c.reader().head_v().unwrap()["block_hash"].as_str().unwrap().to_owned();
    let j = ok(c.attest_account(json!({"eth_rpc": "https://rpc.example", "address": "0x8C8b2664De28e5287158db4DB65D448638871b74", "field": "nonce"}).to_string(), "true".into()));
    let v = wait(&mut c, &j);
    assert_eq!((j["sends"].as_bool(), v["applied_block"].as_u64(), v["statement_id"].as_str()), (Some(true), Some(23300), Some("0xabc")));
    assert!(!v["tail"].as_str().unwrap().contains("--fetch-only"));
    let j = ok(c.attest_log(json!({"eth_rpc": "https://rpc.example", "anchor_block_hash": bh, "tx_index": 4, "log_index": 0}).to_string(), "true".into()));
    let v = wait(&mut c, &j);
    assert_eq!((v["applied_block"].as_u64(), v["verified"].as_bool()), (Some(23300), Some(true)));
    // the follower: refused without confirm, then a job that stops on SIGTERM
    let fol = c.dir.join("bin").join("lc-follower");
    std::fs::write(&fol, "#!/bin/sh\necho \"follower $*\"\ntrap 'echo stopped; exit 0' TERM\nwhile :; do sleep 1; done\n").unwrap();
    std::process::Command::new("chmod").arg("755").arg(&fol).status().unwrap();
    let cfg = c.dir.join("f.json");
    std::fs::write(&cfg, "{}").unwrap();
    assert!(err(c.follower_start(fol.display().to_string(), cfg.display().to_string(), String::new())).contains("confirm"));
    assert!(err(c.follower_start(fol.display().to_string(), "/nonexistent.json".into(), "true".into())).contains("no such config"));
    let j = ok(c.follower_start(fol.display().to_string(), cfg.display().to_string(), "true".into()));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(ok(c.job(j["job"].as_str().unwrap().to_owned()))["state"], "running");
    ok(c.follower_stop(j["job"].as_str().unwrap().to_owned()));
    let v = wait(&mut c, &j);
    assert_eq!(v["exit"], 0);
    assert!(v["tail"].as_str().unwrap().contains("follower run --config") && v["tail"].as_str().unwrap().contains("stopped"));
}

/// A real instance's accounts, recorded as `testdata/instance*.json` holds them: the module's
/// PDAs, config decoding, instance-id check and anchor record against real bytes. `use_defaults`:
/// read it through the module's defaults (asserting they are this instance); otherwise name it.
fn read_recorded_instance(v: &Value, tag: &str, use_defaults: bool) -> Value {
    let prog = v["program"].as_str().unwrap().to_owned();
    let mut m = HashMap::new();
    for (pda, hex) in [("config_pda", "config_hex"), ("store_pda", "store_hex"), ("anchor_pda", "anchor_hex")] {
        m.insert(v[pda].as_str().unwrap().to_owned(), (prog.clone(), unhex(v[hex].as_str().unwrap())));
    }
    let dir = std::env::temp_dir().join(format!("lezlc-real-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut c = LightClient::at(dir);
    c.rpc = Some(std::sync::Arc::new(Chain(m)));
    c.sync_reads = true;
    c.settings["eth_source"] = "logos_module".into();
    if use_defaults {
        assert_eq!((c.settings["program"].as_str(), c.settings["instance"].as_str()), (Some(DEFAULT_PROGRAM), Some(DEFAULT_INSTANCE)), "the defaults are this instance");
        assert_eq!((v["program"].as_str(), v["instance"].as_str()), (Some(DEFAULT_PROGRAM), Some(DEFAULT_INSTANCE)), "the defaults are this instance");
    } else {
        ok(c.set_instance(prog.clone(), v["instance"].as_str().unwrap().to_owned()));
    }
    let i = ok(c.instance());
    assert_eq!(i["instance_id_checked"], true);
    assert_eq!(i["config_pda"], v["config_pda"]);
    assert_eq!(i["store_pda"], v["store_pda"]);
    assert_eq!(i["forks"][7]["epoch"], 353_024);
    let h = ok(c.head());
    assert_eq!(h["instance"], v["instance"]);
    assert_eq!(h["block_hash"], v["anchor_block_hash"]);
    let r = ok(c.is_recorded(v["anchor_block_hash"].as_str().unwrap().to_owned(), String::new()));
    assert_eq!(r["answer"], "recorded");
    assert_eq!(r["anchor_pda"], v["anchor_pda"]);
    assert_eq!(r["record"]["kind"], "block_hash");
    assert_eq!(r["record"]["beacon_slot"], h["slot"], "recorded by the header the store holds");
    h
}

/// The real handoff-capable instance on the public demo chain (accounts read 2026-11-19), named
/// with `set_instance` (the module's default until 2026-12-24).
#[test]
fn the_real_instance_from_the_public_demo_chain() {
    let v: Value = serde_json::from_str(include_str!("../testdata/instance.json")).unwrap();
    read_recorded_instance(&v, "demo", false);
}

/// The instance on the public Logos testnet (LEZ v0.4.1, accounts read 2026-12-24), the module's
/// default: its head is the record's (slot 11,864,864, period 1448, 2 updates, no execution block
/// number in the store; docs/lc-testnet-20261224.md).
#[test]
fn the_real_instance_on_the_public_logos_testnet_is_the_default() {
    assert_eq!(DEFAULT_SEQUENCER, "https://testnet.lez.logos.co");
    let v: Value = serde_json::from_str(include_str!("../testdata/instance-testnet-20261224.json")).unwrap();
    let h = read_recorded_instance(&v, "testnet", true);
    assert_eq!(h["slot"], 11_864_864);
    assert_eq!(h["period"], 1448);
    assert_eq!(h["updates"], 2);
    assert_eq!(h["chain_id"], 11_155_111);
    assert_eq!(h["block_number"], Value::Null);
}

/// Finding 2 of the 2026-11-19 review: a follower started by one load of the module is still seen
/// as running by the next load (after a module-host restart), can be stopped from it, and a second
/// one is refused while it lives.
#[test]
fn a_follower_survives_a_module_reload_and_is_still_seen_and_stopped() {
    let (mut c, _, _, _) = client("reload");
    let fol = c.dir.join("bin").join("lc-follower");
    std::fs::create_dir_all(fol.parent().unwrap()).unwrap();
    std::fs::write(&fol, "#!/bin/sh\ntrap 'echo stopped; exit 0' TERM\nwhile :; do sleep 1; done\n").unwrap();
    std::process::Command::new("chmod").arg("755").arg(&fol).status().unwrap();
    let cfg = c.dir.join("f.json");
    std::fs::write(&cfg, "{}").unwrap();
    let j = ok(c.follower_start(fol.display().to_string(), cfg.display().to_string(), "true".into()));
    let id = j["job"].as_str().unwrap().to_owned();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(err(c.follower_start(fol.display().to_string(), cfg.display().to_string(), "true".into())).contains("still running"), "a second start in the same load is refused");
    // the module host restarts: a new load on the same data folder, the child is not ours any more
    let dir = c.dir.clone();
    std::mem::forget(c); // keep the Child handle from being waited on by this load
    let mut c2 = LightClient::at(dir);
    assert_eq!(ok(c2.job(id.clone()))["state"], "running");
    assert!(err(c2.follower_start(fol.display().to_string(), cfg.display().to_string(), "true".into())).contains(&id));
    ok(c2.follower_stop(id.clone()));
    let mut ended = false;
    for _ in 0..50 {
        if ok(c2.job(id.clone()))["state"] == "ended" {
            ended = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(ended, "stopped from the second load");
    assert!(err(c2.follower_stop(id)).contains("not running"));
}

#[test]
fn redact_keeps_scheme_and_host_only() {
    assert_eq!(chain::redact("https://user:pw@eth.example:8545/v3/KEY?apikey=SECRET"), "https://eth.example:8545");
    assert_eq!(chain::redact("http://127.0.0.1:3530/"), "http://127.0.0.1:3530");
    assert_eq!(jobs::redact_args(&["--eth-rpc".into(), "https://x.example/v2/SECRET".into()]), ["--eth-rpc", "https://x.example"]);
}

/// Finding 4 of the 2026-11-19 review: a slow sequencer never holds the module's thread. The
/// first call answers busy at once and the read goes on in the background; the next call answers
/// from it.
#[test]
fn reads_run_in_the_background_and_a_slow_chain_never_blocks_a_call() {
    struct Wrap(std::sync::Arc<dyn LezRpc + Send + Sync>);
    impl LezRpc for Wrap {
        fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            std::thread::sleep(std::time::Duration::from_millis(700));
            self.0.call(method, params)
        }
    }
    let (mut c, _, _, bh) = client("slow");
    c.sync_reads = false;
    let inner = c.rpc.clone().unwrap();
    c.rpc = Some(std::sync::Arc::new(Wrap(inner)));
    c.settings["eth_source"] = "rpc".into();
    c.settings["beacon"] = "http://127.0.0.1:9".into(); // nothing listens: the Ethereum side fails, the head does not
    let t = std::time::Instant::now();
    let first: Value = serde_json::from_str(&c.head()).unwrap();
    assert!(t.elapsed() < std::time::Duration::from_millis(300), "the call returned at once ({:?})", t.elapsed());
    assert_eq!((first["success"].as_bool(), first["busy"].as_bool()), (Some(false), Some(true)));
    let first_i: Value = serde_json::from_str(&c.instance()).unwrap();
    assert_eq!(first_i["busy"], true);
    let mut head = Value::Null;
    for _ in 0..60 {
        let t = std::time::Instant::now();
        let v: Value = serde_json::from_str(&c.head()).unwrap();
        assert!(t.elapsed() < std::time::Duration::from_millis(300), "no call waits on the chain");
        if v["success"] == true && v["value"]["ethereum"].get("error").is_some_and(|e| !e.as_str().unwrap_or("").contains("ask again")) {
            head = v["value"].clone();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(head["block_hash"], chain::hex0x(&bh));
    assert_eq!((head["ethereum"]["lag_slots"].clone(), head["ethereum"]["lag_unknown"].as_bool()), (Value::Null, Some(true)), "a failed Ethereum read never reads as lag 0");
    assert!(!head["ethereum"]["error"].as_str().unwrap().contains("/eth/v1"), "errors name the host only");
}
