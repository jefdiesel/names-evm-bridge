//! Names Wallet mode, end to end inside the module: a stand-in `names` module (`wallet.rs`
//! `stand_in`) that keeps grants and requests, a stand-in CLI that speaks `--json` and
//! `--emit-call` (files in testdata/cli/), and Ethereum as recorded from Sepolia plus deposits
//! made in the test from the stand-in wallet's values.
//!
//! What is checked: the gate order (access, token source, secret grant), that the module asks
//! for values with the bridge's scopes, contexts and tags, that a deposit stores its index and
//! never its secret, that a claim is built by the CLI with the secret in a 0600 file and proposed
//! as a private call (never proved here), that a failed wallet check shows only "see the Names
//! app", the burn path (built only on the demo vault), and recovery by batches.

use super::*;
use crate::wallet::stand_in;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

const V: &str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
const ANCHOR: &str = "0x5e81a69dd5b2dfd18a00c0021f7954b7971421221897b3ec752a4002561ddd7d";
const CFG: &str = "0x7f1ab05e910781ef1c6bd7747b8221372377dc785bc09e303e687d2d4f284b11";
const USDC: &str = "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e";
const TP: &str = "4VScJ7mtwaanQ5gcSZZw2iAMHYAbLrVmbYKwEGx2eSex";

fn parsed(text: &str) -> Value {
    serde_json::from_str(text).expect("the module answers JSON")
}
fn ok(text: &str) -> Value {
    let v = parsed(text);
    assert_eq!(v["success"], true, "{v}");
    v["value"].clone()
}
fn err(text: &str) -> String {
    let v = parsed(text);
    assert_eq!(v["success"], false, "{v}");
    v["error"].as_str().unwrap().to_owned()
}

/// The stand-in wallet's values: anything deterministic and distinct per input does (the real
/// formula is pinned in lez-bridge `client/tests/kdf_names.rs`).
fn value(scope: &str, ctx_hex: &str, tag: &str, i: u64) -> [u8; 32] {
    util::sha256(&[b"stand-in", scope.as_bytes(), ctx_hex.as_bytes(), tag.as_bytes(), &i.to_be_bytes()])
}

/// The stand-in Names Wallet's state.
#[derive(Default)]
struct Wallet {
    connected: bool,
    accounts: Vec<String>,
    sources: Vec<String>,
    secret_grants: BTreeSet<String>,
    status: BTreeMap<String, Value>,
    proposed: Vec<Value>,
}

fn install(w: Rc<RefCell<Wallet>>) {
    stand_in::reset();
    let x = w.clone();
    stand_in::handle("granted_accounts", move |_| {
        let w = x.borrow();
        json!({ "success": true, "value": { "connected": w.connected, "accounts": w.accounts.iter().map(|a| json!({ "account": a, "account_kind": if a.starts_with("Private/") { "private" } else { "public" } })).collect::<Vec<_>>() } })
    });
    stand_in::answer("request_access", json!({ "request": "acc-1", "kind": "connect", "state": "pending" }));
    let x = w.clone();
    stand_in::handle("token_sources", move |_| {
        json!({ "success": true, "value": x.borrow().sources.iter().map(|t| json!({ "token_program": t, "definitions": [], "app": "lez_bridge" })).collect::<Vec<_>>() })
    });
    let x = w.clone();
    stand_in::handle("propose_token_source", move |args| {
        x.borrow_mut().proposed.push(json!({ "token_source": args }));
        json!({ "success": true, "value": { "request": "ts-1", "kind": "token_source", "state": "pending", "token_program": args[0] } })
    });
    let x = w.clone();
    stand_in::handle("request_status", move |args| {
        let id = args[0].as_str().unwrap_or_default().to_owned();
        match x.borrow().status.get(&id) {
            Some(s) => json!({ "success": true, "value": s }),
            None => json!({ "success": false, "value": null, "error": "no such request" }),
        }
    });
    let x = w.clone();
    stand_in::handle("app_secret", move |args| {
        let w = x.borrow();
        let account = args[0].as_str().unwrap();
        assert!(w.accounts.iter().any(|a| a == account), "asked for an account the wallet didn't give: {account}");
        let scope = args[1].as_str().unwrap();
        if !w.secret_grants.contains(scope) {
            return json!({ "success": true, "value": { "granted": false, "request": { "request": format!("sec-{scope}"), "kind": "secret", "state": "pending", "scope": scope } } });
        }
        let (ctx, tag, first, count) = (args[2].as_str().unwrap(), args[3].as_str().unwrap(), args[4].as_u64().unwrap(), args[5].as_u64().unwrap());
        assert!(count <= 64 && !ctx.starts_with("0x"));
        let values: Vec<String> = (first..first + count).map(|i| util::to_hex(&value(scope, ctx, tag, i))).collect();
        json!({ "success": true, "value": { "granted": true, "account": account, "scope": scope, "tag": tag, "first": first, "values": values } })
    });
    let x = w.clone();
    stand_in::handle("propose_private_call", move |args| {
        let mut w = x.borrow_mut();
        let id = format!("pc-{}", w.proposed.iter().filter(|p| p.get("private_call").is_some()).count() + 1);
        w.proposed.push(json!({ "private_call": args, "id": id }));
        w.status.insert(id.clone(), json!({ "request": id, "kind": "private_call", "state": "pending", "check": "running" }));
        json!({ "success": true, "value": { "request": id, "kind": "private_call", "state": "pending", "check": "running" } })
    });
    let x = w;
    stand_in::handle("cancel_request", move |args| {
        let id = args[0].as_str().unwrap_or_default().to_owned();
        x.borrow_mut().status.insert(id.clone(), json!({ "request": id, "state": "cancelled" }));
        json!({ "success": true, "value": { "request": id, "state": "cancelled" } })
    });
}

/// Sepolia as recorded, plus deposits the test makes (leaf 5 onwards, under the anchor).
struct Vault {
    replay: Box<dyn EthSource + Send>,
    extra: Vec<Value>,
}

impl EthSource for Vault {
    fn describe(&self) -> String {
        "recorded Sepolia plus test deposits".into()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        // The deposit desk (tests that set one): 0.3%, no vault fee.
        if data.len() == 4 + 64 && data[..4] == util::selector("quote(address,uint32)") {
            let i = data[4 + 63] as usize;
            let denom = [100_000_000u128, 1_000_000_000, 10_000_000_000][i.min(2)];
            let words = [denom, 0, denom * 30 / 10_000, denom + denom * 30 / 10_000];
            return Ok(words.iter().flat_map(|v| wallet::u256(*v)).collect());
        }
        if data == eth::calldata("feeBps()", &[]).as_slice() {
            return Ok(wallet::u256(30).to_vec());
        }
        if data == eth::calldata("depositCount()", &[]).as_slice() {
            let mut w = [0u8; 32];
            w[24..].copy_from_slice(&(5 + self.extra.len() as u64).to_be_bytes());
            return Ok(w.to_vec());
        }
        if data.len() == 36 && data[..4] == util::selector("commitmentUsed(bytes32)") {
            let c = util::to_hex(&data[4..]);
            return Ok(wallet::u256(u128::from(self.extra.iter().any(|l| l["data"].as_str().is_some_and(|d| d.contains(&c))))).to_vec());
        }
        self.replay.call(to, data)
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        self.replay.block(tag).or_else(|_| self.replay.block("0xb8fb75"))
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        self.replay.block_by_hash(hash)
    }
    fn logs(&self, a: &[u8; 20], t: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        let mut l = self.replay.logs(a, t, from, to)?;
        l.extend(self.extra.iter().filter(|_| (from..=to).contains(&12_122_997)).cloned());
        Ok(l)
    }
    fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> {
        self.replay.code_len(a)
    }
    fn chain_id(&self) -> Result<u64, String> {
        Ok(11_155_111)
    }
}

/// A `Deposit` log for commitment `c` at `leaf` (block 12,122,997, under the recorded anchor).
fn deposit_log(c: &[u8; 32], leaf: u64, denom_index: u64) -> Value {
    let mut data = Vec::new();
    data.extend_from_slice(&wallet::u256(u128::from(denom_index)));
    data.extend_from_slice(c);
    data.extend_from_slice(&wallet::u256(u128::from(leaf)));
    data.extend_from_slice(&util::sha256(&[b"root", &leaf.to_be_bytes()]));
    json!({
        "address": "0x8c8b2664de28e5287158db4db65d448638871b74", "blockNumber": "0xb8fb75", "transactionHash": format!("0x{}", "77".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), format!("0x000000000000000000000000{}", &USDC[2..])], "data": hex0x(&data), "removed": false,
    })
}

/// A module in Names Wallet mode, with a stand-in CLI that speaks --json and --emit-call.
fn bridge(name: &str, extra: Vec<Value>) -> (Bridge, PathBuf) {
    let root = std::env::temp_dir().join(format!("lez-bridge-names-{name}-{}-{}", std::process::id(), now_ms()));
    let _ = std::fs::remove_dir_all(&root);
    let wallet = root.join("reader");
    std::fs::create_dir_all(&wallet).unwrap();
    std::fs::write(wallet.join("storage.json"), "{}").unwrap();
    let td = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cli");
    let script = format!(
        r#"#!/bin/sh
D={td}
echo "ARGV $*" >> "$TMPDIR/argv.log"
J=0
while [ "$1" = "--sequencer" ] || [ "$1" = "--dry-run" ] || [ "$1" = "--json" ]; do
  case "$1" in --sequencer) shift 2;; --json) J=1; shift;; *) shift;; esac
done
arg() {{ want=$1; shift; while [ $# -gt 0 ]; do [ "$1" = "$want" ] && {{ echo "$2"; return; }}; shift; done; }}
case "$1" in
  --help) echo "Usage: lez-bridge [--json] [--names-app APP]";;
  show) cat $D/show.json;;
  attest) cat $D/attest-show.json;;
  claim-attested)
    K=$(arg --secret-file "$@"); P=$(arg --emit-call "$@")
    echo "SECRET_FILE $K BYTES $(wc -c | tr -d ' ')" >> "$TMPDIR/argv.log"
    echo '{{"event":"phase","phase":"fetch","at_ms":1}}'
    if [ "$(arg --index "$@")" = "6" ]; then
      echo '{{"event":"error","code":"already_claimed","message":"deposit already claimed: its nullifier is spent; nothing sent","sent":false,"local_only":true}}'; exit 1
    fi
    echo '{{"event":"plan","root":"0xbe","recipient":"B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT","recipient_kind":"one_time","sponsor":"20000000","float":"80000000"}}'
    cp $D/claim-call.json "$P"; chmod 600 "$P"
    echo "{{\"event\":\"result\",\"ok\":true,\"emitted\":\"$P\",\"message_bytes\":6595,\"fee_payer\":\"account\",\"recipient\":\"B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT\",\"recipient_kind\":\"one_time\",\"sponsored\":true,\"sponsor\":\"20000000\",\"root\":\"0xbe\",\"dry_run\":true}}"
    echo "private call written (human text, stderr)" >&2;;
  burn)
    P=$(arg --emit-call "$@")
    cp $D/burn-call.json "$P"
    echo "{{\"event\":\"result\",\"ok\":true,\"emitted\":\"$P\",\"message_bytes\":82,\"fee_payer\":\"wallet\",\"exit_commitment\":\"$(arg --exit "$@")\",\"dry_run\":true}}";;
  *) echo "Error: fake cli: unknown $1"; exit 2;;
esac
"#
    );
    let program = root.join("lez-bridge");
    std::fs::write(&program, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = Config::default();
    cfg.deployment = config::sepolia_demo_v2();
    // These tests exercise the fake-CLI Names-mode setup (no live LEZ RPC on 127.0.0.1:3250).
    cfg.deployment.lez_rpc.clear();
    assert!(cfg.names_wallet(), "Names Wallet mode is the default");
    cfg.cli = Some(program.display().to_string());
    cfg.wallet_dir = Some(wallet.display().to_string());
    cfg.tmp_dir = Some(root.join("tmp").display().to_string());
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    let replay = crate::tests::replay();
    let mut b = Bridge { data: root.join("data"), cfg, fixtures: None, registry_cache: None, eth_override: Some(Box::new(Vault { replay, extra })), relayed: Default::default() };
    b.relayed.deposit_guard_off = true; // these bridges are closed today; the gate has its own tests (tests_v8.rs)
    (b, root)
}

fn connected(w: &Rc<RefCell<Wallet>>) {
    let mut w = w.borrow_mut();
    w.connected = true;
    w.accounts = vec![format!("Private/{V}"), "Public/6NAoZKXE14LJGeeASmpzpwvsuDLUDB2r6v2a2dXa4f4f".into()];
}

fn asked(method: &str) -> Vec<Value> {
    stand_in::asked().into_iter().filter(|(m, _)| m == method).map(|(_, a)| a).collect()
}

fn ctx_hex(denom: u128) -> String {
    util::to_hex(&wallet::deposit_context(&util::hex32(CFG).unwrap(), &util::eth_address(USDC).unwrap(), denom))
}

/// What a deposit of index `i` (dUSDC 100) commits to, from the stand-in wallet's value.
fn commitment_of(i: u64) -> [u8; 32] {
    let k = value("RFP022/deposit", &ctx_hex(100_000_000), "RFP022/ck", i);
    wallet::deposit_commitment(&k, &util::lez_account(V).unwrap(), &util::eth_address(USDC).unwrap(), 100_000_000, &util::hex32(CFG).unwrap())
}

#[test]
fn the_status_asks_for_access_then_proposes_the_bridged_tokens_once() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    let (mut b, root) = bridge("status", vec![]);
    let s = ok(&b.wallet_status());
    assert_eq!((s["mode"].as_str(), s["connected"].as_bool(), s["needs"].as_str()), (Some("names"), Some(false), Some("connect")));
    let r = ok(&b.wallet_connect());
    assert_eq!(r["request"], "acc-1");
    assert_eq!(asked("request_access")[0][0], wallet::ACCESS_REASON);
    connected(&w);
    let s = ok(&b.wallet_status());
    assert_eq!(s["needs"], "token_source", "{s}");
    assert_eq!(s["token_source"]["request"]["request"], "ts-1");
    // The definitions carry the bridge config's decimals (show --json), not the deployment's.
    let p = asked("propose_token_source");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0][0], TP);
    let defs: Value = serde_json::from_str(p[0][1].as_str().unwrap()).unwrap();
    assert_eq!(defs[0]["definition"], "FBqNAwJs9T4eNDw9pQXxXrLZNcnR1sTnnBEYzhudLQZJ");
    assert_eq!(defs[0]["decimals"], 6);
    assert_eq!(defs[1]["decimals"], 18);
    assert_eq!(defs[0]["origin"], "Sepolia 0xAc207b9Bfebf3eF7C26297eA6AbaDeEcCC4Aa71e");
    assert_eq!(defs[1]["origin"], "Sepolia native ETH");
    // Waiting: asked again, it is not proposed twice.
    w.borrow_mut().status.insert("ts-1".into(), json!({ "request": "ts-1", "state": "pending" }));
    assert_eq!(ok(&b.wallet_status())["needs"], "token_source");
    assert_eq!(asked("propose_token_source").len(), 1);
    w.borrow_mut().sources.push(TP.into());
    let s = ok(&b.wallet_status());
    assert!(s["needs"].is_null(), "{s}");
    assert_eq!(s["accounts"][0]["account"], V);
    // The wallet's accounts are the module's accounts.
    let a = ok(&b.accounts());
    assert_eq!(a["suggested"], V);
    assert!(ok(&b.holdings())["note"].as_str().unwrap().contains("Bridged tokens"));
    // A failed check reads as "see the Names app", in general terms only.
    w.borrow_mut().status.insert("x".into(), json!({ "request": "x", "kind": "private_call", "state": "pending", "check": "failed", "error": "V holds 3 dUSDC" }));
    let r = ok(&b.wallet_request("x".into()));
    assert!(r["error"].as_str().unwrap().contains("Open the Names app"));
    assert!(!r.to_string().contains("3 dUSDC"));
    assert!(err(&b.set_wallet_mode("other".into())).contains("names"));
    assert_eq!(ok(&b.set_wallet_mode("cli".into()))["wallet"], "cli");
    assert_eq!(ok(&b.wallet_status())["mode"], "cli");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_deposit_request_takes_the_wallets_value_and_keeps_only_its_index() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    // Index 0 is already deposited on Ethereum (e.g. from this phrase on another computer).
    let (mut b, root) = bridge("deposit", vec![deposit_log(&commitment_of(0), 5, 0)]);
    let first = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert_eq!(first["needs"], "secret", "{first}");
    assert_eq!(first["request"]["scope"], "RFP022/deposit");
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    // The values asked for: the bridge's scope, context and tag, a batch of 64 from 0.
    let a = asked("app_secret");
    assert_eq!(a.last().unwrap(), &json!([format!("Private/{V}"), "RFP022/deposit", ctx_hex(100_000_000), "RFP022/ck", 0, 64]));
    // Index 0 is used on Ethereum, so this is index 1.
    assert_eq!(r["derivation"]["index"], 1, "{r}");
    assert_eq!(r["commitment"], hex0x(&commitment_of(1)));
    let k1 = util::to_hex(&value("RFP022/deposit", &ctx_hex(100_000_000), "RFP022/ck", 1));
    let stored = b.store().load().unwrap();
    assert_eq!(stored["deposits"][0]["key_index"], 1);
    assert!(stored["deposits"][0].get("secret").is_none(), "{stored}");
    for text in [r.to_string(), stored.to_string(), std::fs::read_to_string(root.join("tmp/argv.log")).unwrap_or_default()] {
        assert!(!text.contains(&k1), "the claim secret left the module");
    }
    assert!(r["export_text"].as_str().unwrap().contains("restoring the wallet from its recovery phrase restores it"));
    // The next one takes the next index; a public account or one the wallet didn't give is refused.
    assert_eq!(ok(&b.make_deposit_request("dUSDC".into(), "0".into(), "".into()))["derivation"]["index"], 2);
    assert!(err(&b.make_deposit_request("dUSDC".into(), "0".into(), "6NAoZKXE14LJGeeASmpzpwvsuDLUDB2r6v2a2dXa4f4f".into())).contains("isn't one of the private accounts"));
    // A public request for an account the wallet gave as private: the wallet is asked for it as a
    // public account first (Receive into a public account: a_public_account_receives_…).
    assert!(err(&b.make_public_deposit_request("dUSDC".into(), "0".into(), V.into(), "true".into())).contains("take this app's access back"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_claim_is_built_by_the_cli_and_proposed_never_proved_here() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    // The deposit of index 0 is leaf 5 on Ethereum (under the anchor).
    let (mut b, root) = bridge("claim", vec![deposit_log(&commitment_of(0), 5, 0)]);
    let rootword = hex0x(&util::sha256(&[b"root", &5u64.to_be_bytes()]));
    let dir = b.data.join("material").join(format!("{}-{}", &ANCHOR[2..14], &rootword[2..14]));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("eth_getProof.json"), "{}").unwrap();
    std::fs::write(dir.join("header.rlp.hex"), "0x").unwrap();
    // Recovery finds it (index 0), and adds it to this computer's list.
    let found = ok(&b.recover(V.into(), "20".into()));
    assert_eq!(found["found"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["found"][0]["key_index"], 0);
    let id = found["found"][0]["id"].as_str().unwrap().to_owned();
    // Gate order: the token source first; nothing is built or proposed before.
    let gated = ok(&b.claim_plan(id.clone()));
    assert_eq!(gated["needs"]["needs"], "token_source", "{gated}");
    assert!(asked("propose_private_call").is_empty());
    w.borrow_mut().sources.push(TP.into());
    let plan = ok(&b.claim_plan(id.clone()));
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["wallet"], "names");
    assert_eq!(plan["recipient"], "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT");
    assert_eq!(plan["call"]["message_bytes"], 6595);
    assert_eq!(plan["call"]["accounts"], 7);
    assert!(plan.get("message").is_none() && !plan.to_string().contains("abababab"), "the message (it holds k) stays out of replies");
    assert!(asked("propose_private_call").is_empty(), "planning proposes nothing");
    // The secret reached the CLI on stdin only: no file, and argv never had it.
    let argv = std::fs::read_to_string(root.join("tmp/argv.log")).unwrap();
    assert!(argv.contains("SECRET_FILE - BYTES 66"), "{argv}");
    let k0 = util::to_hex(&value("RFP022/deposit", &ctx_hex(100_000_000), "RFP022/ck", 0));
    assert!(!argv.contains(&k0));
    let line = argv.lines().find(|l| l.contains("claim-attested")).unwrap();
    assert!(line.contains("--json claim-attested") && line.contains("--secret-file") && line.contains("--emit-call") && line.contains(&format!("--from {V}")), "{line}");
    let leftovers: Vec<_> = std::fs::read_dir(root.join("tmp")).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("k-") || n.starts_with("call")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Claiming proposes exactly the call the CLI built, from V.
    let job = ok(&b.claim(id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!((job["state"].as_str(), job["phase"].as_str(), job["wallet"].as_str()), (Some("running"), Some("approve"), Some("names")), "{job}");
    let p = asked("propose_private_call");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0][0], format!("Private/{V}"));
    let sent: Value = serde_json::from_str(p[0][1].as_str().unwrap()).unwrap();
    let built: Value = serde_json::from_str(include_str!("../testdata/cli/claim-call.json")).unwrap();
    assert_eq!(sent, built);
    assert!(p[0][2].as_str().unwrap().starts_with("Claim 100 dUSDC from Sepolia"));
    let jid = job["id"].as_str().unwrap().to_owned();
    // Asked again while it is with the wallet: the same job, no second proposal.
    let again = ok(&b.claim(id.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(again["id"], jid.as_str());
    assert_eq!(asked("propose_private_call").len(), 1);
    // A busy wallet while polling: the job as last known, with a note, no wait in the module.
    stand_in::script("request_status", vec![stand_in::busy()]);
    let j = ok(&b.job(jid.clone()));
    assert_eq!(j["state"], "running", "{j}");
    assert!(j["note"].as_str().unwrap().contains("busy"), "{j}");
    assert!(stand_in::slept().is_empty());
    assert!(err(&b.pause_job(jid.clone())).contains("Names app"));
    // The person approves; the wallet proves; it lands.
    for (state, phase) in [("running", "prove"), ("running", "submit")] {
        w.borrow_mut().status.insert("pc-1".into(), json!({ "request": "pc-1", "state": state, "check": "ready", "phase": phase }));
        let j = ok(&b.job(jid.clone()));
        assert_eq!(j["phase"], phase);
        assert_eq!(j["can_cancel"], phase == "prove");
    }
    w.borrow_mut().status.insert("pc-1".into(), json!({ "request": "pc-1", "state": "done", "check": "ready", "tx": "f40c" }));
    let end = ok(&b.job(jid.clone()));
    assert_eq!((end["state"].as_str(), end["result"]["tx"].as_str()), (Some("done"), Some("f40c")));
    assert!(ok(&b.jobs())["jobs"].as_array().unwrap().iter().any(|j| j["id"] == jid.as_str()));
    let list = ok(&b.deposits());
    assert_eq!(list["deposits"][0]["stage"], "claimed", "{list}");
    // Nothing secret in the module's own files.
    for f in ["wallet.json", "positions.json"] {
        assert!(!std::fs::read_to_string(b.data.join(f)).unwrap().contains(&k0), "{f}");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_refused_check_or_claim_shows_no_details_and_cancel_goes_to_the_wallet() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    w.borrow_mut().sources.push(TP.into());
    let (mut b, root) = bridge("refused", vec![deposit_log(&commitment_of(0), 5, 0), deposit_log(&commitment_of(1), 6, 0)]);
    let rootword = hex0x(&util::sha256(&[b"root", &6u64.to_be_bytes()]));
    let dir = b.data.join("material").join(format!("{}-{}", &ANCHOR[2..14], &rootword[2..14]));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("eth_getProof.json"), "{}").unwrap();
    std::fs::write(dir.join("header.rlp.hex"), "0x").unwrap();
    let found = ok(&b.recover(V.into(), "20".into()));
    assert_eq!(found["found"].as_array().unwrap().len(), 2, "{found}");
    // Leaf 6's claim: the CLI's local diagnosis refuses it before anything is built.
    let id6 = found["found"].as_array().unwrap().iter().find(|d| d["key_index"] == 1).unwrap()["id"].as_str().unwrap().to_owned();
    let plan = ok(&b.claim_plan(id6.clone()));
    assert_eq!((plan["ok"].as_bool(), plan["error"]["code"].as_str()), (Some(false), Some("already_claimed")), "{plan}");
    assert_eq!(b.store().deposit(&id6).unwrap()["claimed"], true);
    assert!(err(&b.claim(id6, json!({ "claim_early": true, "confirm_weaker": true }).to_string())).contains("already claimed"));
    assert!(asked("propose_private_call").is_empty());
    // Leaf 5: proposed; the wallet's check fails; then a second one is cancelled.
    let id5 = found["found"].as_array().unwrap().iter().find(|d| d["key_index"] == 0).unwrap()["id"].as_str().unwrap().to_owned();
    let job = ok(&b.claim(id5.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    w.borrow_mut().status.insert("pc-1".into(), json!({ "request": "pc-1", "state": "pending", "check": "refused", "error": "It takes 5 dUSDC from your account" }));
    let j = ok(&b.job(job["id"].as_str().unwrap().into()));
    assert_eq!(j["state"], "failed");
    assert_eq!(j["error"]["code"], "wallet_check");
    assert!(j["error"]["message"].as_str().unwrap().contains("Open the Names app"));
    assert!(!j.to_string().contains("5 dUSDC"));
    let job2 = ok(&b.claim(id5.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    let drawn = b.store().deposit(&id5).unwrap();
    assert_eq!(drawn["claim_early"], true);
    let rows = ok(&b.deposits());
    let row = rows["deposits"].as_array().unwrap().iter().find(|r| r["id"] == id5.as_str()).unwrap();
    let step = row["timeline"].as_array().unwrap().iter().find(|t| t["step"] == "suggested").unwrap();
    assert_eq!(step["label"], "Random privacy delay skipped, by your choice", "{row}");
    let c = ok(&b.cancel_job(job2["id"].as_str().unwrap().into()));
    assert_eq!(c["state"], "cancelled", "{c}");
    assert_eq!(asked("cancel_request").len(), 1);
    // Refused, nothing sent: the choice to wait is back, with the same time.
    let _ = ok(&b.deposits());
    let back = b.store().deposit(&id5).unwrap();
    assert!(back["claim_early"].is_null() && back["claim_early_at"].is_null(), "{back}");
    assert_eq!(back["claim_after"], drawn["claim_after"]);
    assert!(err(&b.claim(id5, "{}".into())).contains("random"), "and the wait holds again");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_burn_is_built_from_the_wallets_exit_value_and_proposed_only_where_it_can_be_released() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().sources.push(TP.into());
    let (mut b, root) = bridge("redeem", vec![]);
    let lez = std::sync::Arc::new(BurnLez::for_deployment(&b.cfg.deployment, 10));
    b.relayed.rpc_override = Some(lez);
    let to = "0x00000000000000000000000000000000000000be";
    let first = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert_eq!(first["needs"], "secret");
    assert_eq!(first["request"]["scope"], "RFP022/exit");
    w.borrow_mut().secret_grants.insert("RFP022/exit".into());
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert_eq!(plan["pieces"].as_array().unwrap().len(), 1, "{plan}");
    let cfg = util::hex32(CFG).unwrap();
    let (usdc, dest) = (util::eth_address(USDC).unwrap(), util::eth_address(to).unwrap());
    let ctx = util::to_hex(&wallet::exit_context(&cfg, &usdc, 100_000_000, &dest, 0));
    let a = asked("app_secret");
    assert_eq!(a.last().unwrap(), &json!([format!("Private/{V}"), "RFP022/exit", ctx, "RFP022/ek", 0, 1]));
    let k = value("RFP022/exit", &ctx, "RFP022/ek", 0);
    assert_eq!(plan["pieces"][0]["exit_commitment"], hex0x(&wallet::exit_commitment(&k, &dest, &usdc, 100_000_000, 0, &cfg)));
    assert!(!plan.to_string().contains(&util::to_hex(&k)));
    // The demo vault can never release: the call is built natively (to show it) and not proposed.
    let built = ok(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(built["proposed"], false, "{built}");
    assert_eq!(built["call"]["declared"]["debits"][0]["amount"], "100000000");
    assert_eq!(built["call"]["message_bytes"], 145);
    assert!(asked("propose_private_call").is_empty());
    let argv = std::fs::read_to_string(root.join("tmp/argv.log")).unwrap_or_default();
    assert!(!argv.lines().any(|l| l.contains(" burn ")), "Names-mode burn must not invoke the CLI: {argv}");
    // Where exits can be released, the piece is proposed and its index is used up.
    if let Some((_, reg)) = b.registry_cache.as_mut() {
        reg["vault"]["exits_possible"] = Value::from(true);
    }
    let plan2 = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    let job = ok(&b.redeem(plan2["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job["wallet"], "names", "{job}");
    let p = asked("propose_private_call");
    assert_eq!(p.len(), 1);
    assert!(p[0][2].as_str().unwrap().starts_with("Redeem 100 dUSDC"));
    let st = b.wstate().unwrap();
    assert_eq!(st["exit_next"].as_object().unwrap().values().next().unwrap(), 1);
    // The next plan takes index 1.
    let plan3 = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert_eq!(plan3["pieces"][0]["key_index"], 1);
    let exits = ok(&b.exits());
    assert!(exits["exits"].as_array().unwrap().iter().any(|e| e["stage"] == "proposed"), "{exits}");
    // A burn proposal that got no answer is never proposed again from that plan (it could burn
    // twice if the first one is approved).
    stand_in::script("propose_private_call", vec![Value::from(stand_in::NO_ANSWER)]);
    let e = err(&b.redeem(plan3["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e.contains("won't propose this piece again"), "{e}");
    let e = err(&b.redeem(plan3["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e.contains("proposed already"), "{e}");
    assert_eq!(asked("propose_private_call").len(), 2);
    let _ = std::fs::remove_dir_all(root);
}

/// The recorded chain, going on: every new deposit is in a block of its own, after everything recorded.
struct GrowingVault(Vault);

const NEXT_BLOCK: u64 = 12_500_000; // after the recorded final block

impl EthSource for GrowingVault {
    fn describe(&self) -> String {
        self.0.describe()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        self.0.call(to, data)
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let mut b = self.0.block(tag)?;
        if tag == "latest" {
            b.number = NEXT_BLOCK + self.0.extra.len() as u64;
        }
        Ok(b)
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        self.0.block_by_hash(hash)
    }
    fn logs(&self, a: &[u8; 20], t: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        let mut l = self.0.replay.logs(a, t, from, to.min(12_122_997)).unwrap_or_default();
        l.extend(self.0.extra.iter().filter(|x| (from..=to).contains(&u64::from_str_radix(&x["blockNumber"].as_str().unwrap()[2..], 16).unwrap())).cloned());
        Ok(l)
    }
    fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> {
        self.0.code_len(a)
    }
    fn chain_id(&self) -> Result<u64, String> {
        self.0.chain_id()
    }
}

/// The same wallet on two computers, on one chain that goes on: a number the vault has seen is never handed out
/// again; one that was only shown is (the chain can't know it), and then the vault takes the commitment once
/// (`CommitmentUsed`, vault/test/BridgeVault.t.sol), both computers follow the one deposit, and the next number is fresh.
#[test]
fn a_wallet_restored_on_a_second_computer_goes_on_after_the_numbers_on_the_chain() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let mut chain: Vec<Value> = Vec::new();
    let ask = |b: &mut Bridge| ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    let pay = |chain: &mut Vec<Value>, r: &Value| {
        let c = util::hex32(r["commitment"].as_str().unwrap()).unwrap();
        let used = chain.iter().any(|l| l["data"].as_str().unwrap().contains(&util::to_hex(&c)));
        if !used {
            let leaf = 5 + chain.len() as u64;
            let mut log = deposit_log(&c, leaf, 0);
            log["blockNumber"] = json!(format!("0x{:x}", NEXT_BLOCK + chain.len() as u64));
            chain.push(log);
        }
        !used // the vault's own rule: a used commitment reverts, and the money stays with the sender
    };
    let grown = |chain: &[Value]| -> Option<Box<dyn EthSource + Send>> { Some(Box::new(GrowingVault(Vault { replay: crate::tests::replay(), extra: chain.to_vec() }))) };
    let computer = |name: &str, chain: &[Value]| {
        let (mut b, root) = bridge(name, vec![]);
        b.eth_override = grown(chain);
        (b, root)
    };
    // Computer A makes and pays numbers 0 and 1, and shows number 2 without paying it.
    let (mut a, root_a) = computer("second-a", &chain);
    for want in [0, 1] {
        let r = ask(&mut a);
        assert_eq!(r["derivation"]["index"], want, "{r}");
        assert!(pay(&mut chain, &r));
        a.eth_override = grown(&chain);
    }
    let shown = ask(&mut a);
    assert_eq!(shown["derivation"]["index"], 2);
    // Computer B: the same phrase, nothing on its disk, the same chain. It goes on after what was paid.
    let (mut b, root_b) = computer("second-b", &chain);
    assert!(b.store().load().unwrap()["deposits"].as_array().unwrap().is_empty());
    let same = ask(&mut b);
    assert_eq!(same["derivation"]["index"], 2, "never 0 or 1 again: {same}");
    assert_eq!(same["commitment"], shown["commitment"], "a number only shown on A is not on any chain");
    // Both pay: the first is taken, the second is refused by the vault.
    assert!(pay(&mut chain, &same));
    assert!(!pay(&mut chain, &shown));
    assert_eq!(chain.len(), 3);
    // Either computer goes on with number 3, B's next and A's next alike; a third computer too.
    for x in [&mut a, &mut b] {
        x.eth_override = grown(&chain);
        assert_eq!(ask(x)["derivation"]["index"], 3);
    }
    let (mut c, root_c) = computer("second-c", &chain);
    assert_eq!(ask(&mut c)["derivation"]["index"], 3);
    // And a new computer finds all three deposits again.
    let (mut d, root_d) = computer("second-d", &chain);
    let found: Vec<u64> = ok(&d.recover(V.into(), "20".into()))["found"].as_array().unwrap().iter().map(|x| x["key_index"].as_u64().unwrap()).collect();
    assert_eq!(found, [0, 1, 2]);
    for r in [root_a, root_b, root_c, root_d] {
        let _ = std::fs::remove_dir_all(r);
    }
}

#[test]
fn recovery_reads_batches_past_the_gap() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    // Indexes 0 and 60: the second is within the gap of the first batch's end, so a second
    // batch is read; nothing past it.
    let (mut b, root) = bridge("recover", vec![deposit_log(&commitment_of(0), 5, 0), deposit_log(&commitment_of(60), 6, 0)]);
    let r = ok(&b.recover(V.into(), "20".into()));
    let idx: Vec<u64> = r["found"].as_array().unwrap().iter().map(|d| d["key_index"].as_u64().unwrap()).collect();
    assert_eq!(idx, [0, 60], "{r}");
    let calls: HashMap<String, usize> = asked("app_secret").iter().fold(HashMap::new(), |mut m, a| {
        *m.entry(format!("{}:{}", a[2].as_str().unwrap(), a[4])).or_default() += 1;
        m
    });
    assert_eq!(calls.get(&format!("{}:64", ctx_hex(100_000_000))), Some(&1), "{calls:?}");
    assert!(!calls.contains_key(&format!("{}:128", ctx_hex(100_000_000))));
    assert_eq!(r["exits"]["available"], true);
    assert_eq!(r["exits"]["method"], "recover_exits");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn recovery_sets_denom_text_stage_and_scans_past_64_when_gap_exceeds_batch() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    // Index 70 only (0..63 empty), with gap 100: scan must continue past 64 and populate
    // denom_text and stage on the recovered row (R6).
    let (mut b, root) = bridge("recover-r6", vec![deposit_log(&commitment_of(70), 5, 0)]);
    let r = ok(&b.recover(V.into(), "100".into()));
    let found = r["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{r}");
    assert_eq!(found[0]["key_index"], 70);
    assert_eq!(found[0]["denom_text"], "100", "{found:?}");
    assert!(matches!(found[0]["stage"].as_str(), Some("waiting" | "claimable" | "finalized" | "included" | "claimed")), "{found:?}");
    let _ = std::fs::remove_dir_all(root);
}

/// `app_secret` and `granted_accounts` answering busy: asked again, the same value, one deposit;
/// a wallet busy past the cap says so (not "install the Names app") and keeps nothing.
#[test]
fn a_busy_wallet_is_asked_again_for_secrets_and_accounts() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("busy", vec![]);
    stand_in::script("granted_accounts", vec![stand_in::busy()]);
    stand_in::script("app_secret", vec![stand_in::busy(), stand_in::busy()]);
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert_eq!(r["commitment"], hex0x(&commitment_of(0)), "{r}");
    assert_eq!(asked("app_secret").len(), 3);
    assert_eq!(b.store().load().unwrap()["deposits"].as_array().unwrap().len(), 1);
    // Busy past the cap: the busy words, nothing stored.
    stand_in::handle("app_secret", |_| stand_in::busy());
    let e = err(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert!(e.contains("Names Wallet is busy; nothing was sent; try again") && !e.contains("install"), "{e}");
    assert_eq!(b.store().load().unwrap()["deposits"].as_array().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

/// A private claim proposal that got no answer: not proposed again while it may be waiting in the
/// Names app (approved there, the wallet proves and sends it itself).
#[test]
fn a_private_claim_that_got_no_answer_is_not_proposed_again_at_once() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    w.borrow_mut().sources.push(TP.into());
    let (mut b, root) = bridge("claim-noanswer", vec![deposit_log(&commitment_of(0), 5, 0)]);
    let rootword = hex0x(&util::sha256(&[b"root", &5u64.to_be_bytes()]));
    let dir = b.data.join("material").join(format!("{}-{}", &ANCHOR[2..14], &rootword[2..14]));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("eth_getProof.json"), "{}").unwrap();
    std::fs::write(dir.join("header.rlp.hex"), "0x").unwrap();
    let found = ok(&b.recover(V.into(), "20".into()));
    let id = found["found"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(ok(&b.claim_plan(id.clone()))["ok"], true);
    let opts = json!({ "claim_early": true, "confirm_weaker": true }).to_string();
    stand_in::script("propose_private_call", vec![Value::from(stand_in::NO_ANSWER)]);
    let e = err(&b.claim(id.clone(), opts.clone()));
    assert!(e.contains("may be waiting in the Names app"), "{e}");
    let e = err(&b.claim(id.clone(), opts.clone()));
    assert!(e.contains("doesn't propose it again"), "{e}");
    assert_eq!(asked("propose_private_call").len(), 1);
    // The person looked: proposed, once.
    let job = ok(&b.claim(id.clone(), json!({ "claim_early": true, "confirm_weaker": true, "after_uncertain": true }).to_string()));
    assert_eq!(job["state"], "running", "{job}");
    assert_eq!(asked("propose_private_call").len(), 2);
    let _ = std::fs::remove_dir_all(root);
}

// ── Receive from Ethereum (modules/NAMES-RECEIVE.md) ─────────────────────

/// The deposit request carries the page's own code (same bytes as web/deposit's request.js), its
/// link and QR, and the digits to compare; with no desk the steps go to the vault as before.
#[test]
fn a_deposit_request_carries_the_page_s_code_and_link() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("code", vec![]);
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    let c = r["commitment"].as_str().unwrap().to_owned();
    let d = b.deployment().clone();
    let code = crate::request::encode(d.chain_id, &d.vault, &util::eth_address(USDC).unwrap(), 0, 100_000_000, &util::hex32(&c).unwrap()).unwrap();
    assert_eq!(r["request"], code.as_str());
    assert!(code.starts_with("logosdep1") && code.len() == 155, "{code}");
    assert_eq!(r["request_url"], format!("https://nameswallet.app/bridge/#{code}"));
    assert_eq!(r["request_qr"]["text"], r["request_url"]);
    assert_eq!(r["compare"]["first"], &c[2..8]);
    assert_eq!(r["compare"]["last"], &c[c.len() - 6..]);
    let cb = util::hex32(&c).unwrap();
    assert_eq!(r["compare"]["words"], json!(crate::compare::words(&cb)));
    assert_eq!(r["compare"]["words_text"], r["compare"]["words"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect::<Vec<_>>().join(" \u{b7} "));
    assert!(r["eip681"].is_string() && r["bridge_fee"].is_null(), "no desk on this deployment: {r}");
    assert_eq!(r["steps"][1]["to"], util::checksum_address(&d.vault));
    assert!(r["export_text"].as_str().unwrap().contains(&code));
    let _ = std::fs::remove_dir_all(root);
}

/// An Ethereum that fails the test if anything reads it.
struct NoEth;
impl EthSource for NoEth {
    fn describe(&self) -> String {
        "no reads allowed".into()
    }
    fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> {
        panic!("receive_request read Ethereum")
    }
    fn block(&self, _: &str) -> Result<eth::BlockInfo, String> {
        panic!("receive_request read Ethereum")
    }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> {
        panic!("receive_request read Ethereum")
    }
    fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
        panic!("receive_request read Ethereum")
    }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
        panic!("receive_request read Ethereum")
    }
    fn chain_id(&self) -> Result<u64, String> {
        panic!("receive_request read Ethereum")
    }
}

/// A LEZ endpoint that fails the test if anything calls it.
struct NoLez;
impl lez::LezRpc for NoLez {
    fn call(&self, method: &str, _: Value) -> Result<Value, lez::Problem> {
        panic!("receive_request called Logos {method}")
    }
    fn describe(&self) -> String {
        "no calls allowed".into()
    }
}

/// `receive_request(id)` gives a stored deposit's code again, the same bytes as the reply that
/// made it, with no wallet call, no CLI run and no chain read; unknown ids and deposits whose
/// stored data can't rebuild the code are refused, never guessed.
#[test]
fn receive_request_rebuilds_the_same_code_without_any_call() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("again", vec![]);
    let first = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    let id = first["deposit"]["id"].as_str().unwrap().to_owned();
    // From here on, any wallet, CLI or chain call fails the test.
    let asked_before = stand_in::asked().len();
    let argv = root.join("tmp").join("argv.log");
    let argv_before = std::fs::read_to_string(&argv).unwrap_or_default();
    b.eth_override = Some(Box::new(NoEth));
    b.relayed.rpc_override = Some(std::sync::Arc::new(NoLez));
    let again = ok(&b.receive_request(id.clone()));
    assert_eq!(again["request"], first["request"], "byte for byte the first code");
    assert_eq!((&again["link"], &again["request_url"]), (&first["request_url"], &first["request_url"]));
    assert_eq!(again["request_qr"], first["request_qr"]);
    assert_eq!(again["compare"], first["compare"]);
    assert_eq!(again["compare"]["words"].as_array().unwrap().len(), 4);
    assert_eq!((again["symbol"].as_str(), again["denom_text"].as_str(), again["amount_text"].as_str()), (Some("dUSDC"), first["denom_text"].as_str(), Some("100 dUSDC")), "{again}");
    assert_eq!((again["stage"].as_str(), again["claimed"].as_bool(), again["id"].as_str()), (Some("unknown"), Some(false), Some(id.as_str())));
    assert_eq!(again["vault"], util::checksum_address(&b.deployment().vault));
    assert!(again.get("secret").is_none() && !again.to_string().contains("key_index"));
    assert_eq!(stand_in::asked().len(), asked_before, "no Names call");
    assert_eq!(std::fs::read_to_string(&argv).unwrap_or_default(), argv_before, "no CLI run");
    // The stage as receive_status last saw it.
    let mut row = b.store().deposit(&id).unwrap();
    row["receive"] = json!({ "stage": "claimable", "text": "Ready to claim." });
    b.store().put_deposit(row.clone()).unwrap();
    let again = ok(&b.receive_request(id.clone()));
    assert_eq!((again["stage"].as_str(), again["text"].as_str()), (Some("claimable"), Some("Ready to claim.")));
    // Unknown id; empty id.
    assert!(err(&b.receive_request("dep-nope".into())).contains("there is no deposit dep-nope"));
    assert!(err(&b.receive_request(" ".into())).contains("give a deposit id"));
    // A deposit from a build that kept no vault: refused, not guessed from today's deployment.
    let mut old = row.clone();
    old["id"] = json!("dep-old");
    for k in ["vault", "chain_id", "deployment", "request"] {
        old.as_object_mut().unwrap().remove(k);
    }
    b.store().put_deposit(old).unwrap();
    let e = err(&b.receive_request("dep-old".into()));
    assert!(e.contains("older build") && e.contains("Nothing was guessed"), "{e}");
    // A kept code that no longer matches the stored details: refused.
    let mut bad = row.clone();
    bad["id"] = json!("dep-bad");
    bad["denom_index"] = json!(1);
    b.store().put_deposit(bad).unwrap();
    assert!(err(&b.receive_request("dep-bad".into())).contains("does not match"));
    let _ = std::fs::remove_dir_all(root);
}

/// The rebuilt code equals the page's own vectors (web/deposit/test/vectors/request-v1.json) for
/// every valid vector whose amount and chain fit a stored deposit.
#[test]
fn receive_request_rebuilds_the_page_s_request_vectors() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w);
    let (mut b, root) = bridge("again-vectors", vec![]);
    b.eth_override = Some(Box::new(NoEth));
    let doc: Value = serde_json::from_str(include_str!("../../../../web/deposit/test/vectors/request-v1.json")).unwrap();
    let mut n = 0;
    for (i, v) in doc["valid"].as_array().unwrap().iter().enumerate() {
        let r = &v["request"];
        let (Ok(chain), Ok(amount)) = (r["chainId"].as_str().unwrap().parse::<u64>(), r["amount"].as_str().unwrap().parse::<u128>()) else { continue };
        let id = format!("dep-vec-{i}");
        b.store().put_deposit(json!({ "id": id, "eth_token": r["token"], "symbol": "X", "denom_index": r["denomIndex"], "denom": amount.to_string(),
            "commitment": r["commitment"], "chain_id": chain, "vault": r["vault"], "deployment": "elsewhere" })).unwrap();
        let again = ok(&b.receive_request(id));
        assert_eq!(again["request"], v["string"], "{}", v["name"]);
        assert_eq!(again["link"], format!("https://nameswallet.app/bridge/#{}", v["string"].as_str().unwrap()));
        assert!(again["amount_text"].is_null(), "no known deployment: no amount in words");
        n += 1;
    }
    assert!(n >= 3, "{n} vectors fit");
    let _ = std::fs::remove_dir_all(root);
}

/// A deployment with a deposit desk: the steps go through the desk with its quoted fee, and there
/// is no direct-to-vault link (it would skip the fee).
#[test]
fn a_desk_deployment_deposits_through_the_desk_with_its_fee() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("desk", vec![]);
    let desk = "0x6b7F38D05751b1ed432a0A0d377A63cFB8c4DBc5";
    b.cfg.deployment.desk = desk.into();
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert!(r["eip681"].is_null() && r["qr"].is_null(), "{r}");
    assert_eq!(r["bridge_fee"]["amount"], "300000");
    assert_eq!(r["bridge_fee"]["total"], "100300000");
    assert_eq!(r["bridge_fee"]["percent_text"], "0.3%");
    assert_eq!(r["bridge_fee"]["text"], "Bridge fee 0.3 dUSDC (0.3% of 100 dUSDC); you send 100.3 dUSDC in all.");
    assert_eq!(r["total"], "100300000");
    // Approve the desk for the total, then depositWithFee on the desk (no LEZ key).
    let approve = r["steps"][0]["data"].as_str().unwrap();
    assert!(approve.starts_with("0x095ea7b3") && approve.contains(&desk[2..].to_lowercase()), "{approve}");
    assert_eq!(r["steps"][1]["to"], desk);
    assert!(r["steps"][1]["data"].as_str().unwrap().starts_with("0xa93bf283"));
    assert!(r["request"].as_str().unwrap().starts_with("logosdep1"), "the page's code is the same either way");
    let _ = std::fs::remove_dir_all(root);
}

/// A public account given to this app: the request is made from that account's values, kept as
/// public, with the "Not private" notice in the reply; it needs the confirmation; recovery finds it.
#[test]
fn a_public_account_receives_with_the_not_private_notice() {
    const P: &str = "6NAoZKXE14LJGeeASmpzpwvsuDLUDB2r6v2a2dXa4f4f";
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("public", vec![]);
    assert!(err(&b.make_public_deposit_request("dUSDC".into(), "0".into(), format!("Public/{P}"), "false".into())).contains("confirm"));
    let r = ok(&b.make_public_deposit_request("dUSDC".into(), "0".into(), format!("Public/{P}"), "true".into()));
    assert_eq!(r["account_kind"], "public", "{r}");
    assert_eq!(asked("app_secret").last().unwrap()[0], format!("Public/{P}"));
    let k = value("RFP022/deposit", &ctx_hex(100_000_000), "RFP022/ck", 0);
    let c = wallet::deposit_commitment(&k, &util::lez_account(P).unwrap(), &util::eth_address(USDC).unwrap(), 100_000_000, &util::hex32(CFG).unwrap());
    assert_eq!(r["commitment"], hex0x(&c));
    assert_eq!(r["compare"]["words"], json!(crate::compare::words(&c)));
    assert_eq!(r["compare"]["words_text"], crate::compare::words_text(&c));
    assert_eq!(r["derivation"]["account"], format!("Public/{P}"));
    assert!(r["not_private"]["text"].as_str().unwrap().starts_with(crate::relayed::PRIVACY_LINE));
    let stored = b.store().load().unwrap();
    assert_eq!((stored["deposits"][0]["account"].as_str(), stored["deposits"][0]["account_kind"].as_str()), (Some(P), Some("public")));
    assert!(stored["deposits"][0].get("secret").is_none());
    assert!(!r.to_string().contains(&util::to_hex(&k)), "no key in the reply");
    // A public account the wallet didn't give, the app already connected: an error with what to
    // do (the wallet makes no request for it), never a needs without a request.
    let other = "Public/2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let e = err(&b.make_public_deposit_request("dUSDC".into(), "0".into(), other.into(), "true".into()));
    assert!(e.contains("take this app's access back") && e.contains(other), "{e}");
    // Recovery from the public account's values finds the deposit once it is in the vault.
    let (mut b2, root2) = bridge("public-recover", vec![deposit_log(&c, 5, 0)]);
    let found = ok(&b2.recover(format!("Public/{P}"), "20".into()));
    assert_eq!(found["found"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["found"][0]["account_kind"], "public");
    let _ = (std::fs::remove_dir_all(root), std::fs::remove_dir_all(root2));
}

/// Every `needs` carries a request the wallet made; anything else is an error with a message
/// (2026-11-14 on a test machine: "needs public_account" with no sheet behind it).
#[test]
fn a_needs_always_carries_a_request_the_wallet_made() {
    const P: &str = "6NAoZKXE14LJGeeASmpzpwvsuDLUDB2r6v2a2dXa4f4f";
    let pending = json!({ "success": true, "value": { "request": "acc-9", "kind": "connect", "state": "pending" } });
    let fresh = || {
        let w = Rc::new(RefCell::new(Wallet::default()));
        install(w.clone());
        w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
        let (b, root) = bridge("needs", vec![]);
        (w, b, root)
    };
    let ask = |b: &mut Bridge| b.make_public_deposit_request("dUSDC".into(), "0".into(), format!("Public/{P}"), "true".into());
    // Not connected: the wallet makes a connect request (through request_access_with when listed).
    let (_w, mut b, root) = fresh();
    stand_in::answer("get_config", json!({ "features": ["request_access_with"] }));
    stand_in::answer("request_access_with", pending["value"].clone());
    let n = ok(&ask(&mut b));
    assert_eq!((n["needs"].as_str(), n["request"]["request"].as_str()), (Some("connect"), Some("acc-9")), "{n}");
    // request_access_with refused or not dispatched: the plain request_access, still a real request.
    for answer in [json!({ "success": false, "value": null, "error": "unknown option" }), Value::from(stand_in::UNREACHABLE)] {
        let (_w, mut b, root2) = fresh();
        stand_in::answer("get_config", json!({ "features": ["request_access_with"] }));
        stand_in::script("request_access_with", vec![answer]);
        let n = ok(&ask(&mut b));
        assert_eq!(n["request"]["request"], "acc-1", "{n}");
        let _ = std::fs::remove_dir_all(root2);
    }
    // Busy past the cap, or no answer: an error, no needs.
    let (_w, mut b, root3) = fresh();
    stand_in::handle("request_access", |_| stand_in::busy());
    assert!(err(&ask(&mut b)).contains("busy; nothing was sent"));
    let (_w, mut b, root4) = fresh();
    stand_in::script("request_access", vec![Value::from(stand_in::NO_ANSWER)]);
    assert!(err(&ask(&mut b)).contains("didn't answer"));
    // The wallet answers "approved" with no request: with the account, on; without it, an error.
    let (w, mut b, root5) = fresh();
    stand_in::answer("request_access", json!({ "request": null, "kind": "connect", "state": "approved", "accounts": [format!("Public/{P}")] }));
    // granted_accounts said "not connected", then request_access said approved with the account
    // (a race): the request goes on, no needs.
    w.borrow_mut().accounts = vec![format!("Public/{P}")];
    let r = ok(&ask(&mut b));
    assert!(r.get("needs").is_none() && r["commitment"].is_string(), "{r}");
    let (_w, mut b, root6) = fresh();
    stand_in::answer("request_access", json!({ "request": null, "kind": "connect", "state": "approved", "accounts": ["Private/x"] }));
    assert!(err(&ask(&mut b)).contains("made no request"));
    assert!(wallet::needs("connect", &json!({ "request": null }), "m").is_err());
    assert!(wallet::needs("connect", &json!({ "request": "" }), "m").is_err());
    assert!(wallet::needs("connect", &Value::Null, "m").is_err());
    for r in [root, root3, root4, root5, root6] {
        let _ = std::fs::remove_dir_all(r);
    }
}

/// Names with `grant_add_account`: an app that has access asks for one more public account with
/// request_access_with; each of the wallet's four answers is followed as it is meant.
#[test]
fn with_grant_add_account_the_wallet_is_asked_to_add_the_account() {
    const P2: &str = "Public/2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let setup = |name: &str| {
        let w = Rc::new(RefCell::new(Wallet::default()));
        install(w.clone());
        connected(&w);
        w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
        stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "features": ["request_access_with", "grant_add_account"] }));
        let (b, root) = bridge(name, vec![]);
        (w, b, root)
    };
    let ask = |b: &mut Bridge| b.make_public_deposit_request("dUSDC".into(), "0".into(), P2.into(), "true".into());
    // 1. A real pending request: needs public_account with its id; the hint names the account.
    let (_w, mut b, r1) = setup("add-pending");
    stand_in::answer("request_access_with", json!({ "request": "add-1", "kind": "connect", "state": "pending", "account_hint": P2 }));
    let n = ok(&ask(&mut b));
    assert_eq!((n["needs"].as_str(), n["request"]["request"].as_str()), (Some("public_account"), Some("add-1")), "{n}");
    let a = asked("request_access_with");
    assert_eq!(a[0][1], json!({ "account_hint": P2 }).to_string());
    assert!(asked("request_access").is_empty(), "no fallback to request_access (it makes no request for an app that has access)");
    // 2. Not now: the screen polls wallet_request and shows the wallet's own words.
    let (w, mut b, r2) = setup("add-rejected");
    let words = format!("{P2} wasn't added (the person chose Not now); the app still sees the accounts it had");
    w.borrow_mut().status.insert("add-1".into(), json!({ "request": "add-1", "kind": "connect", "state": "rejected", "error": words }));
    let s = ok(&b.wallet_request("add-1".into()));
    assert_eq!((s["state"].as_str(), s["error"].as_str()), (Some("rejected"), Some(words.as_str())));
    // 3. An account the wallet doesn't hold: the wallet's error, not our revoke-and-retry text.
    let (_w, mut b, r3) = setup("add-not-held");
    let held = format!("the Names wallet doesn't hold {P2}, so it can't be added to this app's access");
    stand_in::refuse("request_access_with", &held);
    let e = err(&ask(&mut b));
    assert_eq!(e, held);
    // 4. Already given (approved, no request): carry on to the deposit request.
    let (w, mut b, r4) = setup("add-given");
    stand_in::script("granted_accounts", vec![json!({ "success": true, "value": { "connected": true, "accounts": [{ "account": format!("Private/{V}"), "account_kind": "private" }] } })]);
    w.borrow_mut().accounts.push(P2.into());
    stand_in::answer("request_access_with", json!({ "request": null, "kind": "connect", "state": "approved", "accounts": [P2] }));
    let r = ok(&ask(&mut b));
    assert!(r.get("needs").is_none() && r["commitment"].is_string(), "{r}");
    // A wallet that can't add an account: without request_access_with (not dispatched), or one
    // that answers "approved" and made nothing (the account still not in the grant): the
    // revoke-and-connect-again words. (Names lists no features to other apps, so nothing is
    // probed: the answer tells.)
    let (_w, mut b, r5) = setup("add-none");
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4" }));
    stand_in::script("request_access_with", vec![Value::from(stand_in::UNREACHABLE)]);
    let e = err(&ask(&mut b));
    assert!(e.contains("take this app's access back") && e.contains(P2), "{e}");
    let (_w, mut b, r6) = setup("add-old");
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4" }));
    stand_in::answer("request_access_with", json!({ "request": null, "kind": "connect", "state": "approved", "accounts": [format!("Private/{V}")] }));
    let e = err(&ask(&mut b));
    assert!(e.contains("take this app's access back") && e.contains(P2), "{e}");
    let _ = std::fs::remove_dir_all(r6);
    for r in [r1, r2, r3, r4, r5] {
        let _ = std::fs::remove_dir_all(r);
    }
}

#[test]
fn names_deposit_request_returns_reading_mid_scan_then_finishes() {
    struct SlowVault {
        inner: Vault,
        finalized: u64,
        latest: u64,
        delay: std::sync::Arc<std::sync::Mutex<std::time::Duration>>,
    }
    impl EthSource for SlowVault {
        fn describe(&self) -> String { "slow-vault".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.inner.call(to, data) }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            match tag {
                "finalized" => Ok(eth::BlockInfo { number: self.finalized, hash: format!("0x{}", "11".repeat(32)), timestamp: 1_794_600_000 }),
                "latest" => Ok(eth::BlockInfo { number: self.latest, hash: format!("0x{}", "22".repeat(32)), timestamp: 1_794_600_100 }),
                _ => self.inner.block(tag),
            }
        }
        fn block_by_hash(&self, h: &str) -> Result<Option<eth::BlockInfo>, String> { self.inner.block_by_hash(h) }
        fn logs(&self, a: &[u8; 20], t: &[u8; 32], f: u64, to: u64) -> Result<Vec<Value>, String> {
            let d = *self.delay.lock().unwrap();
            if !d.is_zero() {
                std::thread::sleep(d);
            }
            if to - f + 1 > 10 {
                return Err("mock refused eth_getLogs: maximum 10 blocks".into());
            }
            self.inner.logs(a, t, f, to)
        }
        fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> { self.inner.code_len(a) }
        fn chain_id(&self) -> Result<u64, String> { self.inner.chain_id() }
    }

    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("r3-names-dep-reading", vec![]);
    let start = b.cfg.deployment.vault_create_block;
    let finalized = start + 500;
    let latest = finalized + 10;
    let delay = std::sync::Arc::new(std::sync::Mutex::new(std::time::Duration::from_millis(20)));
    b.eth_override = Some(Box::new(SlowVault {
        inner: Vault { replay: crate::tests::replay(), extra: vec![] },
        finalized,
        latest,
        delay: delay.clone(),
    }));
    b.relayed.log_reader.budget_override = Some(std::time::Duration::from_millis(15));

    let first = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert!(first["reading"].is_object(), "expected reading progress, got: {first}");
    assert!(first["commitment"].is_null(), "must not return commitment while mid-scan: {first}");

    *delay.lock().unwrap() = std::time::Duration::ZERO;
    b.relayed.log_reader.budget_override = Some(std::time::Duration::from_secs(8));
    let second = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert!(second.get("reading").is_none(), "finished call must not carry reading: {second}");
    assert!(second["commitment"].is_string(), "expected deposit request on retry: {second}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn wallet_connect_and_check_now_clear_cooldown_while_timer_polls_do_not() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    let (mut b, root) = bridge("r5-poll-vs-check-now", vec![]);

    // Put the wallet in unreachable cooldown via wallet_status.
    stand_in::script("granted_accounts", vec![Value::from(stand_in::UNREACHABLE)]);
    assert!(err(&b.wallet_status()).contains("isn't reachable"));
    let count_after_first = stand_in::asked().len();
    // A second wallet_status immediately hits the 30 s cooldown (no new raw call).
    assert!(err(&b.wallet_status()).contains("isn't reachable"));
    assert_eq!(stand_in::asked().len(), count_after_first);

    // Repeated 2.5 s timer polls (`wallet_request`) within 30 s must NOT clear the cooldown or
    // make any new raw call.
    w.borrow_mut().status.insert("acc-1".into(), json!({ "request": "acc-1", "kind": "connect", "state": "pending" }));
    for _ in 0..5 {
        stand_in::advance_ms(2_500);
        assert!(err(&b.wallet_request("acc-1".into())).contains("isn't reachable"));
    }
    assert_eq!(stand_in::asked().len(), count_after_first, "timer polls must not make a new raw call within 30 s");

    // Manual "Check now" (`wallet_request_now`) clears the cooldown and makes one new raw call.
    let req = ok(&b.wallet_request_now("acc-1".into()));
    assert_eq!(req["state"], "pending");
    assert_eq!(stand_in::asked().len(), count_after_first + 1);

    // If "Check now" itself sees an absent wallet (`object_unavailable`), the cooldown is re-armed
    // and subsequent timer polls again make no raw calls within 30 s.
    stand_in::script("request_status", vec![stand_in::transport_err(r#"{"code":"object_unavailable","message":"x","origin":"names"}"#)]);
    assert!(err(&b.wallet_request_now("acc-1".into())).contains("isn't reachable"));
    let count_after_failed_check = stand_in::asked().len();
    assert_eq!(count_after_failed_check, count_after_first + 2);
    stand_in::advance_ms(2_500);
    assert!(err(&b.wallet_request("acc-1".into())).contains("isn't reachable"));
    stand_in::advance_ms(2_500);
    assert!(err(&b.wallet_request("acc-1".into())).contains("isn't reachable"));
    assert_eq!(stand_in::asked().len(), count_after_failed_check);

    // Connect in Settings (`wallet_connect`) clears the cooldown and makes one new raw call.
    let conn = ok(&b.wallet_connect());
    assert_eq!(conn["request"], "acc-1");
    assert_eq!(stand_in::asked().len(), count_after_failed_check + 1);

    // After Connect succeeded (and after any 30 s expiry), a timer poll reaches the wallet again.
    let req2 = ok(&b.wallet_request("acc-1".into()));
    assert_eq!(req2["state"], "pending");
    assert_eq!(stand_in::asked().len(), count_after_failed_check + 2);
    let _ = std::fs::remove_dir_all(root);
}

// ── Round 6: native private burn, checks, and per-deployment LEZ block cache ─

struct BurnLezState {
    config_account: String,
    bridge_program: String,
    config_bytes: Vec<u8>,
    tip: u64,
    blocks: HashMap<u64, Vec<u8>>,
    fail_at: Option<u64>,
    ranges: Vec<(u64, u64)>,
}

struct BurnLez(std::sync::Mutex<BurnLezState>);

fn encode_bridge_config(d: &config::Deployment, global_burn_frozen: bool, token_burn_frozen: &[bool], custom_denoms: Option<&[Vec<u128>]>) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    b.extend([0u8; 32]); // lez_chain_id
    b.extend([0u8; 32]); // zone_id
    b.extend(util::lez_account(&d.token_program).unwrap());
    b.extend([7u8; 32]); // admin
    b.push(0); // pending_admin = None
    b.extend([7u8; 32]); // freezer
    b.extend([7u8; 32]); // attestor
    b.push(0); // mint_frozen
    b.push(u8::from(global_burn_frozen));
    b.extend((d.tokens.len() as u32).to_le_bytes());
    for (idx, tok) in d.tokens.iter().enumerate() {
        b.extend(tok.eth_token);
        b.extend(util::lez_account(&tok.definition).unwrap());
        b.push(tok.decimals);
        let denoms: Vec<u128> = match custom_denoms.and_then(|c| c.get(idx)) {
            Some(list) => list.clone(),
            None if !tok.denoms.is_empty() => tok.denoms.clone(),
            None if tok.decimals == 6 => vec![100_000_000, 1_000_000_000, 10_000_000_000],
            None => vec![10_000_000_000_000_000, 100_000_000_000_000_000, 1_000_000_000_000_000_000],
        };
        b.extend((denoms.len() as u32).to_le_bytes());
        for &v in &denoms {
            b.extend(v.to_le_bytes());
        }
        b.extend((denoms.len() as u32).to_le_bytes());
        for _ in &denoms {
            b.extend(0u64.to_le_bytes()); // claims
        }
        b.extend((denoms.len() as u32).to_le_bytes());
        for _ in &denoms {
            b.extend(0u64.to_le_bytes()); // burns
        }
        b.extend(0u128.to_le_bytes()); // claimed_value
        b.extend(0u128.to_le_bytes()); // burned_value
        b.push(1); // registered
        b.push(0); // mint_frozen
        b.push(u8::from(token_burn_frozen.get(idx).copied().unwrap_or(false)));
    }
    b.push(0); // root_source = stand-in
    b.extend(20_000_000u128.to_le_bytes()); // sponsor_amount
    b
}

impl BurnLez {
    fn for_deployment(d: &config::Deployment, tip: u64) -> Self {
        let bridge_bytes = util::lez_account(&d.bridge_program).unwrap();
        let config_pda = lez::b58(&lez::pda(&bridge_bytes, &lez::CONFIG_SEED));
        let config_bytes = encode_bridge_config(d, false, &[], None);
        BurnLez(std::sync::Mutex::new(BurnLezState {
            config_account: config_pda,
            bridge_program: d.bridge_program.clone(),
            config_bytes,
            tip,
            blocks: HashMap::new(),
            fail_at: None,
            ranges: Vec::new(),
        }))
    }
}

impl lez::LezRpc for BurnLez {
    fn describe(&self) -> String {
        "burn-lez-mock".into()
    }
    fn call(&self, method: &str, params: Value) -> Result<Value, lez::Problem> {
        let mut s = self.0.lock().unwrap();
        match method {
            "getAccount" => {
                let id = params[0].as_str().unwrap_or_default();
                if id == s.config_account {
                    let bytes: Vec<Value> = s.config_bytes.iter().map(|b| json!(b)).collect();
                    let bp = s.bridge_program.clone();
                    Ok(json!({ "nonce": 0, "data": { "actor_states": { bp: bytes } } }))
                } else {
                    Ok(Value::Null)
                }
            }
            "getLastBlockId" => Ok(json!(s.tip)),
            "getBlockRange" => {
                let a = params[0].as_u64().unwrap();
                let b = params[1].as_u64().unwrap();
                assert!(b >= a && b - a < lez::MAX_RANGE);
                s.ranges.push((a, b));
                if s.fail_at.is_some_and(|at| a <= at && at <= b) {
                    return Err(lez::Problem::new("unreachable", "simulated RPC error mid-sync".to_owned()));
                }
                let list: Vec<Value> = (a..=b)
                    .map(|i| {
                        let raw = s.blocks.get(&i).cloned().unwrap_or_else(|| vec![0x01, 0x02]);
                        Value::from(raw.into_iter().map(|x| json!(x)).collect::<Vec<_>>())
                    })
                    .collect();
                Ok(Value::Array(list))
            }
            other => Err(lez::Problem::new("refused", format!("unexpected Logos method {other}"))),
        }
    }
}

/// Names-mode setup with NO developer CLI configured (`cfg.cli = None`) and exits enabled,
/// backed by a mock LEZ RPC and stand-in Names Wallet.
fn native_redeem_bridge(name: &str, tip: u64) -> (Bridge, std::sync::Arc<BurnLez>, Rc<RefCell<Wallet>>, PathBuf) {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().sources.push(TP.into());
    w.borrow_mut().secret_grants.insert("RFP022/exit".into());
    let (mut b, root) = bridge(name, vec![]);
    // No developer CLI at all!
    b.cfg.cli = None;
    b.cfg.deployment.release = "proof".into();
    b.cfg.deployment.bridge = json!({ "genesis_lez_block": 100 });
    let lez = std::sync::Arc::new(BurnLez::for_deployment(&b.cfg.deployment, tip));
    b.relayed.rpc_override = Some(lez.clone());
    // Seed registry cache with exits_possible = true (reads from Sepolia replay + mock LEZ).
    let _ = b.registry_now().unwrap();
    if let Some((_, reg)) = b.registry_cache.as_mut() {
        reg["vault"]["exits_possible"] = Value::from(true);
    }
    (b, lez, w, root)
}

fn exit_e_for(to: &str, denom: u128, index: u64) -> [u8; 32] {
    let cfg = util::hex32(CFG).unwrap();
    let usdc = util::eth_address(USDC).unwrap();
    let dest = util::eth_address(to).unwrap();
    let ctx = util::to_hex(&wallet::exit_context(&cfg, &usdc, denom, &dest, 0));
    let k = value("RFP022/exit", &ctx, "RFP022/ek", index);
    wallet::exit_commitment(&k, &dest, &usdc, denom, 0, &cfg)
}

fn block_with_pda_and_commitments(d: &config::Deployment, commitments: &[[u8; 32]]) -> Vec<u8> {
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let pda = lez::pda(&bridge, &lez::CONFIG_SEED);
    let mut raw = vec![0x42; 16];
    raw.extend_from_slice(&pda);
    for c in commitments {
        raw.extend_from_slice(c);
    }
    raw
}

#[test]
fn native_names_redeem_without_cli_proposes_the_exact_builder_call() {
    let (mut b, _lez, _w, root) = native_redeem_bridge("r6-no-cli", 120);
    assert!(b.cfg.cli.is_none());
    let to = "0x00000000000000000000000000000000000000be";
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    let job = ok(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job["wallet"], "names", "{job}");

    let proposals = asked("propose_private_call");
    assert_eq!(proposals.len(), 1);
    assert_eq!(proposals[0][0], format!("Private/{V}"));
    let proposed_call: Value = serde_json::from_str(proposals[0][1].as_str().unwrap()).unwrap();

    let d = &b.cfg.deployment;
    let tp = util::lez_account(&d.token_program).unwrap();
    let def = util::lez_account(&d.token("dUSDC").unwrap().definition).unwrap();
    let bp = util::lez_account(&d.bridge_program).unwrap();
    let e = util::hex32(plan["pieces"][0]["exit_commitment"].as_str().unwrap()).unwrap();
    let expected = crate::sendback::private_burn_call(&tp, &def, &bp, 100_000_000, &e, config::DEFAULT_MAX_FEE);
    assert_eq!(proposed_call, expected);
    let _ = std::fs::remove_dir_all(root);
}

/// Every file under `dir` that holds `what`.
fn files_with(dir: &std::path::Path, what: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(files_with(&p, what));
        } else if std::fs::read(&p).is_ok_and(|b| String::from_utf8_lossy(&b).contains(what)) {
            out.push(p);
        }
    }
    out
}

/// kill -9 while the CLI builds a claim: the key itself is in no file, and what the CLI wrote is gone at the next start.
/// The module is a second copy of this test program, so that it can really be killed.
#[test]
fn a_module_killed_while_a_claim_is_built_leaves_no_secret() {
    const ROOT: &str = "LEZ_BRIDGE_KILLED_MODULE";
    let k = "ab".repeat(32);
    if let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) {
        let mut cfg = Config::default();
        cfg.cli = Some(root.join("cli").display().to_string());
        cfg.wallet_dir = Some(root.display().to_string());
        let b = Bridge { data: root, cfg, fixtures: None, registry_cache: None, eth_override: None, relayed: Default::default() };
        let r = b.emit(vec!["claim-attested".into()], Some(&[0xab; 32]), std::time::Duration::from_secs(60));
        panic!("not killed: {}", r.err().unwrap_or_default());
    }
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("lez-bridge-killed-{}-{}", std::process::id(), now_ms()));
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    std::fs::write(root.join("storage.json"), "{}").unwrap();
    let script = r#"#!/bin/sh
[ "$1" = "--sequencer" ] && shift 2
[ "$1" = "--help" ] && { echo "Usage: lez-bridge [--json]"; exit; }
[ "$3" = "--secret-file" ] && [ "$4" = "-" ] || exit 2
K=$(cat); printf '{"message":"%s"}' "$K" > "$6"; echo $$ > "$HOME/cli.pid"; exec sleep 60
"#;
    std::fs::write(root.join("cli"), script.replace("$HOME", &root.display().to_string())).unwrap();
    std::fs::set_permissions(root.join("cli"), std::fs::Permissions::from_mode(0o755)).unwrap();
    // As an older build left them, and two files that aren't this module's.
    std::fs::write(root.join("tmp/k-0123456789abcdef"), &k).unwrap();
    std::fs::write(root.join("tmp/k-keep"), "x").unwrap();
    std::fs::write(root.join("tmp/argv.log"), "x").unwrap();
    let mut module = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests_names::a_module_killed_while_a_claim_is_built_leaves_no_secret"])
        .env(ROOT, &root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut waited = 0;
    while !root.join("cli.pid").exists() {
        assert!(waited < 300 && module.try_wait().unwrap().is_none(), "the claim was never being built");
        std::thread::sleep(std::time::Duration::from_millis(100));
        waited += 1;
    }
    module.kill().unwrap(); // SIGKILL
    module.wait().unwrap();
    let left: Vec<_> = files_with(&root, &k).into_iter().filter(|p| !p.ends_with("k-0123456789abcdef")).collect();
    assert_eq!(left.len(), 1, "the CLI's call file only: {left:?}");
    let dir = left[0].parent().unwrap();
    assert!(dir.file_name().unwrap().to_string_lossy().starts_with("calls-"), "{left:?}");
    assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700);

    let _next = Bridge::open(root.clone());
    assert!(files_with(&root, &k).is_empty(), "{:?}", files_with(&root, &k));
    assert!(root.join("tmp/k-keep").exists() && root.join("tmp/argv.log").exists(), "nothing else is touched");
    let cli = std::fs::read_to_string(root.join("cli.pid")).unwrap();
    let _ = std::process::Command::new("/bin/kill").arg(cli.trim()).status();
    let _ = std::fs::remove_dir_all(root);
}

/// The recorded answers plus the vault's release program, which the recording doesn't have.
struct WithImage(Box<dyn EthSource + Send>);
impl EthSource for WithImage {
    fn describe(&self) -> String {
        self.0.describe()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if data[..4] == util::selector("releaseImageId()") { Ok(vec![0x5a; 32]) } else { self.0.call(to, data) }
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        self.0.block(tag)
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        self.0.block_by_hash(hash)
    }
    fn logs(&self, a: &[u8; 20], t: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        self.0.logs(a, t, from, to)
    }
    fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> {
        self.0.code_len(a)
    }
    fn chain_id(&self) -> Result<u64, String> {
        self.0.chain_id()
    }
}

/// Without the proof helper nobody can pay this person out, and no service gets the secret instead:
/// said before the burn, which can't be undone.
#[test]
fn a_missing_proof_helper_is_said_before_the_burn() {
    let to = "0x00000000000000000000000000000000000000be";
    let (mut b, _lez, _w, root) = native_redeem_bridge("payout-helper-said", 120);
    b.cfg.deployment.release = "proof".to_owned();
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    let said = plan["warnings"].to_string();
    assert!(said.contains("no proof helper") && said.contains("before you send anything back") && said.contains("No payout service answers"), "{plan}");
    assert_eq!((plan["payout"]["helper"].as_bool(), plan["payout"]["service"].as_bool()), (Some(false), Some(false)), "{plan}");
    assert!(plan["payout"]["finish_alone"].as_str().unwrap().contains("without any service"), "{plan}");
    assert!(plan["privacy"]["stays_private"].to_string().contains("Which burn pays which release"), "nobody is given the link: {plan}");
    assert!(asked("propose_private_call").is_empty(), "nothing was proposed");

    let reg = ok(&b.registry());
    assert_eq!(reg["payout_helper"]["here"], false, "said before a deposit too: {reg}");
    assert!(reg["payout_helper"]["reason"].as_str().unwrap().contains("no proof helper"));

    // The recorded Ethereum answers hold neither the release program nor the verifier's version.
    let recorded = b.eth_override.take().unwrap();
    b.eth_override = Some(Box::new(WithImage(recorded)));
    let d = b.cfg.deployment.clone();
    b.relayed.verifier_cache.lock().unwrap().insert((d.chain_id, d.vault), "3.2.0".to_owned());
    b.cfg.release_prover = vec![crate::tests_sendback::ok_helper(&root)];
    let reg = ok(&b.registry());
    assert_eq!(reg["payout_helper"]["here"], true, "{}", reg["payout_helper"]);
    let own = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert_eq!(own["payout"]["helper"], true);
    assert!(!own["warnings"].to_string().contains("no proof helper"), "{own}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn native_names_redeem_refuses_wrong_denom_global_freeze_token_freeze_and_already_burned_e() {
    let to = "0x00000000000000000000000000000000000000be";

    // 1. Wrong denomination (piece amount not registered on-chain).
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-refuse-denom", 120);
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    {
        // On-chain config only allows 1,000 and 10,000 dUSDC (not 100 dUSDC).
        let cfg = encode_bridge_config(&b.cfg.deployment, false, &[], Some(&[vec![1_000_000_000, 10_000_000_000], vec![10_000_000_000_000_000]]));
        lez.0.lock().unwrap().config_bytes = cfg;
    }
    let e_msg = err(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_msg.contains("not one of dUSDC's registered denominations"), "{e_msg}");
    assert!(asked("propose_private_call").is_empty());
    let _ = std::fs::remove_dir_all(root);

    // 2. Global burn_frozen.
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-refuse-global-freeze", 120);
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    lez.0.lock().unwrap().config_bytes = encode_bridge_config(&b.cfg.deployment, true, &[], None);
    let e_msg = err(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_msg.contains("Burning is frozen on this bridge"), "{e_msg}");
    assert!(asked("propose_private_call").is_empty());
    let _ = std::fs::remove_dir_all(root);

    // 3. Per-token burn_frozen (dUSDC frozen, ETH not frozen).
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-refuse-token-freeze", 120);
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    lez.0.lock().unwrap().config_bytes = encode_bridge_config(&b.cfg.deployment, false, &[true, false], None);
    let e_msg = err(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_msg.contains("Burning is frozen for dUSDC"), "{e_msg}");
    assert!(asked("propose_private_call").is_empty());
    let _ = std::fs::remove_dir_all(root);

    // 4. E found on chain (burned between planning and redeeming).
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-refuse-e-found", 120);
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    let e0 = util::hex32(plan["pieces"][0]["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut s = lez.0.lock().unwrap();
        s.tip = 125;
        s.blocks.insert(123, block_with_pda_and_commitments(&b.cfg.deployment, &[e0]));
    }
    let e_msg = err(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_msg.contains("already burned") && e_msg.contains("123"), "{e_msg}");
    assert!(asked("propose_private_call").is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cached_block_from_checking_e1_still_refuses_e2_and_resumed_sync_reads_only_new_blocks() {
    let to = "0x00000000000000000000000000000000000000be";
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-e2-cached", 150);

    // Plan a 2-piece redemption (200 dUSDC = 2 x 100 dUSDC -> E1 = index 0, E2 = index 1) while chain is clean.
    let plan = ok(&b.plan_redeem("dUSDC".into(), "200".into(), to.into(), "0".into()));
    let pid = plan["id"].as_str().unwrap().to_owned();
    let e1 = util::hex32(plan["pieces"][0]["exit_commitment"].as_str().unwrap()).unwrap();
    let e2 = util::hex32(plan["pieces"][1]["exit_commitment"].as_str().unwrap()).unwrap();
    assert_ne!(e1, e2);

    // Advance tip to 180 and put E2 (NOT E1!) in block 160 alongside the bridge config PDA.
    {
        let mut s = lez.0.lock().unwrap();
        s.ranges.clear();
        s.tip = 180;
        s.blocks.insert(160, block_with_pda_and_commitments(&b.cfg.deployment, &[e2]));
    }

    // Redeem piece 0 (E1): syncs ONLY new blocks (151..=180), caches block 160 (containing E2),
    // sees E1 is absent, and proposes E1.
    let job1 = ok(&b.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job1["wallet"], "names");
    assert_eq!(
        lez.0.lock().unwrap().ranges,
        vec![(151 - crate::lez_blocks::HEAD_REREAD_BLOCKS, 180)],
        "resumed sync must re-read only head blocks plus new blocks"
    );
    assert_eq!(asked("propose_private_call").len(), 1);

    // Now redeem piece 1 (E2) with tip unchanged (180): zero new getBlockRange calls,
    // yet E2 sitting in the already-cached block 160 MUST still be refused!
    lez.0.lock().unwrap().ranges.clear();
    let refused = err(&b.redeem(pid, json!({ "confirm_weaker": true }).to_string()));
    assert!(refused.contains("already burned") && refused.contains("160"), "{refused}");
    assert!(lez.0.lock().unwrap().ranges.is_empty(), "tip unchanged => no range reads needed");
    assert_eq!(asked("propose_private_call").len(), 1, "E2 must not be proposed");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn restored_wallet_skips_burned_index_zero_and_plans_index_one() {
    let to = "0x00000000000000000000000000000000000000be";
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-restored", 140);
    // Restored wallet: empty local exit_next, while index-0's E is already on chain in block 112.
    assert!(b.wstate().unwrap()["exit_next"].as_object().unwrap().is_empty());
    let e0 = exit_e_for(to, 100_000_000, 0);
    let e1 = exit_e_for(to, 100_000_000, 1);
    lez.0.lock().unwrap().blocks.insert(112, block_with_pda_and_commitments(&b.cfg.deployment, &[e0]));

    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert_eq!(plan["pieces"][0]["key_index"], 1, "{plan}");
    assert_eq!(plan["pieces"][0]["exit_commitment"], hex0x(&e1));

    // Redeeming that fresh index-1 plan succeeds and proposes it.
    let job = ok(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job["wallet"], "names");
    assert_eq!(asked("propose_private_call").len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rpc_error_mid_sync_proposes_nothing_and_preserves_next_block() {
    let to = "0x00000000000000000000000000000000000000be";
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-rpc-err", 120);
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    let pid = plan["id"].as_str().unwrap().to_owned();

    // Advance tip from 120 to 420 (needs 3 ranges: 121..220, 221..320, 321..420) and fail on range 2 (at 250).
    {
        let mut s = lez.0.lock().unwrap();
        s.tip = 420;
        s.fail_at = Some(250);
    }
    let e_msg = err(&b.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert!(e_msg.contains("simulated RPC error") && e_msg.contains("nothing was proposed"), "{e_msg}");
    assert!(asked("propose_private_call").is_empty(), "RPC error mid-sync must propose nothing");

    // Check the on-disk cache: next_block must be 209 (past 109..=208 which succeeded after the 12-block head re-read).
    let d = &b.cfg.deployment;
    let pda = lez::pda(&util::lez_account(&d.bridge_program).unwrap(), &lez::CONFIG_SEED);
    let path = crate::lez_blocks::cache_path(&b.data, &d.name, &pda);
    let cache = crate::lez_blocks::BlockCache::load(&path, &d.name, pda, crate::lez_blocks::genesis_block(d));
    assert_eq!(cache.next_block, 221 - crate::lez_blocks::HEAD_REREAD_BLOCKS);

    // Clear the RPC error: resumed sync re-reads HEAD_REREAD_BLOCKS head blocks plus the remaining ranges, then proposes.
    {
        let mut s = lez.0.lock().unwrap();
        s.fail_at = None;
        s.ranges.clear();
    }
    let job = ok(&b.redeem(pid, json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job["wallet"], "names");
    assert_eq!(lez.0.lock().unwrap().ranges, vec![(197, 296), (297, 396), (397, 420)]);
    assert_eq!(asked("propose_private_call").len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn plan_redeem_and_redeem_return_reading_until_cache_reaches_tip() {
    let to = "0x00000000000000000000000000000000000000be";
    let (mut b, lez, _w, root) = native_redeem_bridge("r6-reading", 499); // 100..=499 = 400 blocks
    // 1000 ms budget with 500 ms pacing => 2 ranges (200 blocks) per call.
    b.relayed.lez_blocks.budget_override_ms = Some(1_000);

    let r1 = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert!(r1["reading"].is_object(), "expected reading progress: {r1}");
    assert_eq!(r1["reading"]["scanned"], 200);
    assert_eq!(r1["reading"]["total"], 400);
    assert!(r1.get("pieces").is_none());

    // Immediate back-to-back retry respects cross-call 500 ms pacing (1 more range starting HEAD_REREAD_BLOCKS earlier => 288 of 400).
    let r1b = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert!(r1b["reading"].is_object(), "expected paced reading progress: {r1b}");
    assert_eq!(r1b["reading"]["scanned"], 300 - crate::lez_blocks::HEAD_REREAD_BLOCKS);
    assert_eq!(r1b["reading"]["total"], 400);

    // After the UI's 1.5 s poll pause, the next call finishes syncing to tip 499 and returns the plan.
    stand_in::advance_ms(1_500);
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert!(plan.get("reading").is_none(), "{plan}");
    assert_eq!(plan["pieces"][0]["key_index"], 0);
    let pid = plan["id"].as_str().unwrap().to_owned();

    // Now advance tip by 350 blocks before redeeming: first redeem returns reading (proposes nothing).
    stand_in::advance_ms(1_500);
    lez.0.lock().unwrap().tip = 849;
    let r2 = ok(&b.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert!(r2["reading"].is_object(), "expected reading progress on redeem: {r2}");
    assert!(asked("propose_private_call").is_empty(), "unfinished sync must not propose");

    // After the poll pause, the next redeem finishes syncing (150 remaining blocks => 2 ranges) and proposes.
    stand_in::advance_ms(1_500);
    let job = ok(&b.redeem(pid, json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job["wallet"], "names");
    assert_eq!(asked("propose_private_call").len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn plan_redeem_and_redeem_answer_reading_while_worker_is_far_behind_then_plan_and_propose_once_done() {
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    struct GatedBurnLez {
        inner: Arc<BurnLez>,
        gate: (Mutex<bool>, Condvar),
    }
    impl lez::LezRpc for GatedBurnLez {
        fn describe(&self) -> String {
            "gated-burn-lez".into()
        }
        fn call(&self, method: &str, params: Value) -> Result<Value, lez::Problem> {
            if method == "getBlockRange" {
                let (m, cv) = &self.gate;
                let mut paused = m.lock().unwrap();
                while *paused {
                    paused = cv.wait(paused).unwrap();
                }
            }
            self.inner.call(method, params)
        }
    }

    let to = "0x00000000000000000000000000000000000000be";
    // genesis = 100, tip = 700 => 601 unread blocks (> 500) => background worker!
    let (mut b, lez, _w, root) = native_redeem_bridge("r7-bg-redeem", 700);
    let gated = Arc::new(GatedBurnLez { inner: lez.clone(), gate: (Mutex::new(true), Condvar::new()) });
    b.relayed.rpc_override = Some(gated.clone());

    // 1. plan_redeem while > 500 blocks behind starts the worker and answers `reading` immediately.
    let r1 = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert!(r1["reading"].is_object(), "expected reading progress: {r1}");
    assert!(r1.get("pieces").is_none());

    // Status call answers "reading" immediately from shared state without blocking on the gate.
    let st1 = ok(&b.lez_blocks_status());
    assert_eq!(st1["state"], "reading");
    assert_eq!(st1["progress"]["target_block"], 700);

    // Unblock the worker and wait until it finishes.
    {
        let (m, cv) = &gated.gate;
        *m.lock().unwrap() = false;
        cv.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let st = ok(&b.lez_blocks_status());
        if st["state"] == "done" {
            assert_eq!(st["progress"]["next_block"], 701);
            break;
        }
        assert_ne!(st["state"], "error", "{st}");
        assert!(Instant::now() < deadline, "timed out waiting for worker before plan");
        std::thread::sleep(Duration::from_millis(25));
    }

    // Now plan_redeem succeeds and returns the plan.
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert!(plan.get("reading").is_none(), "{plan}");
    let pid = plan["id"].as_str().unwrap().to_owned();

    // 2. Advance tip by 600 blocks (701..=1300 => > 500 behind) and pause the gate again:
    // redeem starts the worker and answers `reading` without proposing anything.
    {
        let (m, _) = &gated.gate;
        *m.lock().unwrap() = true;
    }
    lez.0.lock().unwrap().tip = 1_300;
    let r2 = ok(&b.redeem(pid.clone(), json!({ "confirm_weaker": true }).to_string()));
    assert!(r2["reading"].is_object(), "expected reading progress on redeem: {r2}");
    assert!(asked("propose_private_call").is_empty(), "far-behind redeem must not propose");

    // Unblock the worker, wait until done, then redeem proposes the burn.
    {
        let (m, cv) = &gated.gate;
        *m.lock().unwrap() = false;
        cv.notify_all();
    }
    let deadline2 = Instant::now() + Duration::from_secs(15);
    loop {
        let st = ok(&b.lez_blocks_status());
        if st["state"] == "done" {
            assert_eq!(st["progress"]["next_block"], 1_301);
            break;
        }
        assert_ne!(st["state"], "error", "{st}");
        assert!(Instant::now() < deadline2, "timed out waiting for worker before redeem");
        std::thread::sleep(Duration::from_millis(25));
    }

    let job = ok(&b.redeem(pid, json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(job["wallet"], "names", "{job}");
    assert_eq!(asked("propose_private_call").len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn planning_and_redeeming_on_non_releasable_bridge_make_no_get_block_range_calls() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().sources.push(TP.into());
    w.borrow_mut().secret_grants.insert("RFP022/exit".into());
    // Default `bridge(...)` uses `sepolia-demo-v2` whose `release` is "never" (`exits_possible == false`)
    // and which has no `genesis_lez_block`.
    let (mut b, root) = bridge("r7-no-release-no-scan", vec![]);
    assert_eq!(b.cfg.deployment.release, "never");
    let lez = std::sync::Arc::new(BurnLez::for_deployment(&b.cfg.deployment, 50_000));
    b.relayed.rpc_override = Some(lez.clone());

    let to = "0x00000000000000000000000000000000000000be";
    let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
    assert_eq!(plan["exits_possible"], false);
    assert_eq!(plan["pieces"][0]["key_index"], 0);
    assert!(lez.0.lock().unwrap().ranges.is_empty(), "plan_redeem on non-releasable bridge must make no getBlockRange calls");

    let built = ok(&b.redeem(plan["id"].as_str().unwrap().into(), json!({ "confirm_weaker": true }).to_string()));
    assert_eq!(built["proposed"], false);
    assert_eq!(built["call"]["message_bytes"], 145);
    assert!(asked("propose_private_call").is_empty());
    assert!(lez.0.lock().unwrap().ranges.is_empty(), "redeem on non-releasable bridge must make no getBlockRange calls");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn names_mode_refuses_fees_over_denomination_and_u64_max_saved_counters() {
    let to = "0x00000000000000000000000000000000000000be";

    // 1. withdraw_fee + relay_fee > denom refuses cleanly with a plain message (no underflow panic).
    {
        let (mut b, _lez, _w, root) = native_redeem_bridge("m9-fees-over-denom", 120);
        if let Some((_, reg)) = b.registry_cache.as_mut() {
            let tok = reg["tokens"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|t| t["symbol"] == "dUSDC")
                .unwrap();
            tok["denoms"][0]["withdraw_fee"] = json!("80000000"); // 80 dUSDC
            tok["denoms"][0]["relay_fee_menu"] = json!([{ "index": 1, "value": "30000000", "text": "30" }]); // 30 dUSDC (80 + 30 > 100)
        }
        let msg = err(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "1".into()));
        assert!(msg.contains("fees exceed"), "expected plain refusal for fees > denom, got: {msg}");

        // Also when withdraw_fee alone exceeds denom (relay_index = 0).
        if let Some((_, reg)) = b.registry_cache.as_mut() {
            let tok = reg["tokens"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|t| t["symbol"] == "dUSDC")
                .unwrap();
            tok["denoms"][0]["withdraw_fee"] = json!("100000001"); // > 100 dUSDC
        }
        let msg2 = err(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
        assert!(msg2.contains("fees exceed"), "expected plain refusal for withdraw_fee > denom, got: {msg2}");
        let _ = std::fs::remove_dir_all(root);
    }

    // 2. Saved wallet.json exit_next = u64::MAX refuses cleanly in plan_redeem (with and without cached blocks).
    {
        let (mut b, lez, _w, root) = native_redeem_bridge("m9-exit-next-max", 120);
        let key = format!("exit/{V}/{}/100000000/{}/0", USDC, to);
        let mut st = b.wstate().unwrap();
        st["exit_next"][&key] = json!(u64::MAX);
        b.put_wstate(&st).unwrap();
        let msg = err(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
        assert!(msg.contains("overflowed"), "expected overflow refusal with empty cache, got: {msg}");

        // Same when the LEZ block cache is non-empty (exercises the cache scan branch).
        lez.0.lock().unwrap().blocks.insert(110, block_with_pda_and_commitments(&b.cfg.deployment, &[]));
        let msg2 = err(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
        assert!(msg2.contains("overflowed"), "expected overflow refusal with non-empty cache, got: {msg2}");
        let _ = std::fs::remove_dir_all(root);
    }

    // 3. Saved positions.json deposit key_index = u64::MAX refuses cleanly in deposit_request.
    {
        let w = Rc::new(RefCell::new(Wallet::default()));
        install(w.clone());
        connected(&w);
        w.borrow_mut().sources.push(TP.into());
        w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
        let (mut b, root) = bridge("m9-dep-key-max", vec![]);
        let mut dep = store::new_deposit(USDC, "dUSDC", 0, 100_000_000, V, "private", "0x1111111111111111111111111111111111111111111111111111111111111111", "", "wallet");
        dep["key_index"] = json!(u64::MAX);
        b.store().put_deposit(dep).unwrap();
        let msg = err(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
        assert!(msg.contains("overflowed"), "expected overflow refusal on deposit key_index=u64::MAX, got: {msg}");
        let _ = std::fs::remove_dir_all(root);
    }

    // 4. Saved positions.json redemption piece key_index = u64::MAX refuses cleanly in names_redeem before proposing.
    {
        let (mut b, _lez, _w, root) = native_redeem_bridge("m9-redeem-key-max", 120);
        let plan = ok(&b.plan_redeem("dUSDC".into(), "100".into(), to.into(), "0".into()));
        let pid = plan["id"].as_str().unwrap().to_owned();
        let mut saved = b.store().redeem(&pid).unwrap();
        saved["pieces"][0]["key_index"] = json!(u64::MAX);
        b.store().put_redeem(saved).unwrap();
        let msg = err(&b.redeem(pid, json!({ "confirm_weaker": true }).to_string()));
        assert!(msg.contains("overflowed"), "expected overflow refusal on redeem key_index=u64::MAX, got: {msg}");
        assert!(asked("propose_private_call").is_empty(), "must refuse before proposing");
        let _ = std::fs::remove_dir_all(root);
    }
}

/// The wallet's "done" names a transaction, not its block. The withdrawal's status goes by the block, so
/// the module asks LEZ for it, again while LEZ doesn't answer, and keeps it.
#[test]
fn a_finished_burns_block_is_asked_of_lez_and_kept() {
    struct Lez(std::sync::Mutex<(bool, u32)>);
    impl crate::lez::LezRpc for Lez {
        fn describe(&self) -> String {
            "stand-in Logos".into()
        }
        fn call(&self, method: &str, _: Value) -> Result<Value, crate::lez::Problem> {
            assert_eq!(method, "getTransaction");
            let mut s = self.0.lock().unwrap();
            s.1 += 1;
            if s.0 { Ok(json!(["", 91])) } else { Err(crate::lez::http_transport_problem("https://lez.example/", "timed out")) }
        }
    }
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    let clock = crate::retry::clock::FakeClock::new(1_798_000_000_000);
    let (mut b, root) = bridge("done-block", vec![]);
    let lez = std::sync::Arc::new(Lez(std::sync::Mutex::new((false, 0))));
    b.relayed.rpc_override = Some(lez.clone());
    let mut st = b.wstate().unwrap();
    st["jobs"] = json!([{ "id": "wr-1", "kind": "redeem", "subject": "rdm-x", "request": "pc-1", "state": "running", "phase": "confirm", "started": 1_798_000_000_000u64 }]);
    b.put_wstate(&st).unwrap();
    w.borrow_mut().status.insert("pc-1".into(), json!({ "request": "pc-1", "state": "done", "check": "ready", "tx": "f40c" }));
    let j = ok(&b.job("wr-1".into()));
    assert_eq!((j["state"].as_str(), j["result"]["block"].is_null()), (Some("done"), true), "done stays done while Logos is away: {j}");
    let asked_so_far = lez.0.lock().unwrap().1;
    ok(&b.job("wr-1".into()));
    assert_eq!(lez.0.lock().unwrap().1, asked_so_far, "not again within 10 seconds");
    clock.advance_s(11);
    lez.0.lock().unwrap().0 = true;
    assert_eq!(ok(&b.job("wr-1".into()))["result"]["block"], 91);
    let known = lez.0.lock().unwrap().1;
    clock.advance_s(60);
    assert_eq!(ok(&b.job("wr-1".into()))["result"]["block"], 91);
    assert_eq!(lez.0.lock().unwrap().1, known, "known: not asked again");
    let _ = std::fs::remove_dir_all(root);
}

/// The wallet waits about a minute for a block, then says "failed". The transaction may still land:
/// the job keeps running, over a restart too, until LEZ has it, refuses it or half an hour is over.
#[test]
fn a_sent_claim_the_wallet_gave_up_on_is_followed_on_lez() {
    struct Lez(std::sync::Mutex<(Value, Value, bool)>);
    impl crate::lez::LezRpc for Lez {
        fn describe(&self) -> String {
            "stand-in Logos".into()
        }
        fn call(&self, method: &str, _: Value) -> Result<Value, crate::lez::Problem> {
            let s = self.0.lock().unwrap();
            if s.2 {
                return Err(crate::lez::http_transport_problem("https://lez.example/", "timed out"));
            }
            Ok(match method {
                "getTransaction" => s.0.clone(),
                "getTransactionReceipt" => s.1.clone(),
                m => panic!("unexpected {m}"),
            })
        }
    }
    for (name, block, receipt, end) in [
        ("lands", json!(["", 77]), json!({ "success": true }), "done"),
        ("refused", json!(["", 77]), json!({ "success": false }), "failed"),
        ("never", Value::Null, Value::Null, "running"),
    ] {
        let w = Rc::new(RefCell::new(Wallet::default()));
        install(w.clone());
        connected(&w);
        let clock = crate::retry::clock::FakeClock::new(1_798_000_000_000);
        let (mut b, root) = bridge(&format!("sent-{name}"), vec![]);
        let lez = std::sync::Arc::new(Lez(std::sync::Mutex::new((Value::Null, Value::Null, false))));
        b.relayed.rpc_override = Some(lez.clone());
        let tx = util::to_hex(&util::sha256(&[b"r54 tx", name.as_bytes()]));
        let mut st = b.wstate().unwrap();
        st["jobs"] = json!([{ "id": "wr-1", "kind": "claim", "subject": "dep-x", "request": "pc-1", "state": "running", "phase": "confirm", "started": 1_798_000_000_000u64 }]);
        b.put_wstate(&st).unwrap();
        w.borrow_mut().status.insert("pc-1".into(), json!({ "request": "pc-1", "state": "failed", "check": "ready", "phase": "confirm", "tx": tx, "error": "not included: Transaction not found in preconfigured amount of blocks" }));
        let j = ok(&b.job("wr-1".into()));
        assert_eq!((j["state"].as_str(), j["waiting_for_block"].as_bool(), j["can_cancel"].as_bool()), (Some("running"), Some(true), Some(false)), "{name}: {j}");
        assert!(j["note"].as_str().unwrap().contains("hasn't put it in a block yet"), "{j}");
        assert!(j["error"].is_null(), "{j}");
        // The wallet forgets it (restarted) and LEZ is away: still not a failure.
        w.borrow_mut().status.clear();
        clock.advance_s(60);
        lez.0.lock().unwrap().2 = true;
        assert_eq!(ok(&b.job("wr-1".into()))["state"], "running");
        clock.advance_s(60);
        *lez.0.lock().unwrap() = (block, receipt, false);
        if name == "never" {
            assert_eq!(ok(&b.job("wr-1".into()))["state"], "running");
            clock.advance_s(30 * 60);
        }
        let j = ok(&b.job("wr-1".into()));
        assert_eq!(j["state"], end, "{name}: {j}");
        if end == "done" {
            assert_eq!((j["result"]["tx"].as_str(), j["result"]["block"].as_u64()), (Some(tx.as_str()), Some(77)));
        }
        if name == "never" {
            assert_eq!((j["overdue"].as_bool(), j["waiting_for_block"].as_bool(), j["sent_tx"].as_str()), (Some(true), Some(true), Some(tx.as_str())), "{j}");
            assert!(j["error"].is_null() && j["note"].as_str().unwrap().contains("can still land"), "{j}");
        }
        // It stays that way.
        assert_eq!(ok(&b.job("wr-1".into()))["state"], end);
        let _ = std::fs::remove_dir_all(root);
    }
}

/// Remove on a receive (remove.rs) in Names Wallet mode: a code nobody deposited to is removed with
/// no wallet call, its key index is never handed out again, and a deposit made later with the old
/// code is found again by recovery with its own index.
#[test]
fn a_removed_receive_never_gives_its_index_again_and_recovery_brings_it_back() {
    let w = Rc::new(RefCell::new(Wallet::default()));
    install(w.clone());
    connected(&w);
    w.borrow_mut().secret_grants.insert("RFP022/deposit".into());
    let (mut b, root) = bridge("remove", vec![deposit_log(&commitment_of(0), 5, 0)]);
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert_eq!(r["derivation"]["index"], 1, "{r}");
    let id = store::deposit_id(&hex0x(&commitment_of(1)));
    let asked_before = stand_in::asked().len();
    let v = ok(&b.receive_remove(id.clone()));
    assert_eq!((v["removed"].as_bool(), v["code"].as_str()), (Some(true), Some("no_deposit")), "{v}");
    assert_eq!(stand_in::asked().len(), asked_before, "no wallet call");
    assert!(b.store().deposit(&id).is_err());
    // The next request takes index 2: index 1 is never handed out again.
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), V.into()));
    assert_eq!(r["derivation"]["index"], 2, "{r}");
    // Someone deposits with the removed code: recovery brings it back, with its own index.
    let mut late = deposit_log(&commitment_of(1), 6, 0);
    late["blockNumber"] = json!(format!("0x{NEXT_BLOCK:x}"));
    b.eth_override = Some(Box::new(GrowingVault(Vault { replay: crate::tests::replay(), extra: vec![deposit_log(&commitment_of(0), 5, 0), late] })));
    let rec = ok(&b.recover(V.into(), "20".into()));
    let idx: Vec<u64> = rec["found"].as_array().unwrap().iter().map(|d| d["key_index"].as_u64().unwrap()).collect();
    assert!(idx.contains(&1), "{rec}");
    let back = b.store().deposit(&id).unwrap();
    assert_eq!(back["key_index"], 1);
    assert!(back["restored_at"].is_u64(), "{back}");
    assert!(b.store().load().unwrap()["removed_deposits"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(root);
}
