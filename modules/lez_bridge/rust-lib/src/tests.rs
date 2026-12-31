//! Module-level tests: the JSON each method returns, shaped from real data. The CLI is a
//! stand-in that prints output captured from the real binary (testdata/cli/); Ethereum is a
//! replay of answers recorded from Sepolia for the v2 vault (testdata/eth/replay.json, written
//! by the ignored `record_sepolia_replay` test against the live RPC).

use super::*;
use std::collections::HashMap;

const C_V100B: &str = "0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd";
const ANCHOR: &str = "0x5e81a69dd5b2dfd18a00c0021f7954b7971421221897b3ec752a4002561ddd7d";
const ROOT: &str = "0xbe1e080d85207b6b7832392daf38ce65347cabe7902bed16e3251ee03a21d3e8";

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

/// Ethereum as recorded.
struct Replay(HashMap<String, Value>);

impl Replay {
    fn load() -> Replay {
        let v: Value = serde_json::from_str(include_str!("../testdata/eth/replay.json")).expect("replay.json");
        Replay(v.as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
    fn get(&self, k: &str) -> Result<&Value, String> {
        self.0.get(k).ok_or_else(|| format!("not recorded: {k}"))
    }
}

fn block_of(v: &Value) -> eth::BlockInfo {
    eth::BlockInfo { number: v["number"].as_u64().unwrap(), hash: v["hash"].as_str().unwrap().to_owned(), timestamp: v["timestamp"].as_u64().unwrap() }
}

impl EthSource for Replay {
    fn describe(&self) -> String {
        "replay of Sepolia answers".into()
    }
    fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        util::hex_bytes(self.get(&format!("call:{}", hex0x(data)))?.as_str().unwrap())
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let key = format!("block:{tag}");
        match self.0.get(&key) {
            Some(b) => Ok(block_of(b)),
            // A deposit block's time: from the recorded logs' blocks.
            None => Err(format!("not recorded: {key}")),
        }
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        Ok(self.0.get(&format!("hash:{}", hash.to_ascii_lowercase())).filter(|b| !b.is_null()).map(block_of))
    }
    fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        Ok(self.get("logs")?.as_array().unwrap().iter().filter(|l| (from..=to).contains(&u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap())).cloned().collect())
    }
    fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> {
        Ok(self.get(&format!("code:{}", eth::addr_hex(a)))?.as_u64().unwrap() as usize)
    }
    fn chain_id(&self) -> Result<u64, String> {
        Ok(11_155_111)
    }
}

/// The recorded Sepolia answers, for other test modules.
pub(crate) fn replay() -> Box<dyn EthSource + Send> {
    Box::new(Replay::load())
}

/// A module with its own data folder, a stand-in CLI and a wallet folder (CLI wallet mode: the
/// Names Wallet mode's tests are in `tests_names.rs`).
fn bridge(name: &str) -> (Bridge, PathBuf) {
    let root = std::env::temp_dir().join(format!("lez-bridge-mod-{name}-{}-{}", std::process::id(), now_ms()));
    let _ = std::fs::remove_dir_all(&root);
    let data = root.join("data");
    let wallet = root.join("wallet");
    std::fs::create_dir_all(&wallet).unwrap();
    std::fs::write(wallet.join("storage.json"), "{}").unwrap();
    let td = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/cli");
    let script = format!(
        r#"#!/bin/sh
D={td}
echo "ARGV $*" >> "$TMPDIR/argv.log"
while [ "$1" = "--sequencer" ] || [ "$1" = "--dry-run" ]; do if [ "$1" = "--sequencer" ]; then shift 2; else shift; fi; done
case "$1" in
  --help) echo "Usage: lez-bridge";;
  show) cat $D/show.txt;;
  balances) cat $D/balances.txt;;
  attest) cat $D/attest-show.txt;;
  wallet) cat $D/accounts.txt;;
  commitment) echo {C_V100B};;
  exit-commitment) echo 0x0000000000000000000000000000000000000000000000000000000000000007; echo "release nullifier 0x0000000000000000000000000000000000000000000000000000000000000008";;
  claim-attested) case "$*" in *--reveal-recipient*) cat $D/claim-dry-leaf1-reveal.txt;; *) sleep 0.3; cat $D/claim-dry-leaf1.txt;; esac;;
  freeze|unfreeze|set-sponsor|fund-float|register|burn) echo "dry run: simulated in 1.0ms; nothing proven or sent";;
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
    cfg.wallet = "cli".into();
    cfg.cli = Some(program.display().to_string());
    cfg.wallet_dir = Some(wallet.display().to_string());
    cfg.tmp_dir = Some(root.join("tmp").display().to_string());
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    let mut b = Bridge { data: data.clone(), cfg, fixtures: None, registry_cache: None, eth_override: Some(Box::new(Replay::load())), relayed: Default::default() };
    b.relayed.deposit_guard_off = true; // these bridges are closed today; the gate has its own tests (tests_v8.rs)
    (b, root)
}

/// The claim material the real proved claim used for this root and anchor.
fn place_material(b: &Bridge) {
    let dir = b.data.join("material").join(format!("{}-{}", &ANCHOR[2..14], &ROOT[2..14]));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("eth_getProof.json"), "{}").unwrap();
    std::fs::write(dir.join("header.rlp.hex"), "0x").unwrap();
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
    let src = include_str!("lib.rs");
    let start = src.find("pub trait LezBridgeModule").unwrap();
    let end = start + src[start..].find("\n}\n").unwrap();
    let mut names = 0;
    for line in src[start..end].lines().map(str::trim).filter(|l| l.starts_with("fn ")) {
        let name = &line[3..line.find('(').unwrap()];
        assert!(!KEYWORDS.contains(&name), "method {name} is a C++ keyword");
        let params = &line[line.find('(').unwrap() + 1..line.find(')').unwrap()];
        for p in params.split(',').map(str::trim).filter(|p| p.contains(':')) {
            let pname = p.split(':').next().unwrap().trim().trim_start_matches('_');
            assert!(!KEYWORDS.contains(&pname), "{name}: parameter {pname} is a C++ keyword");
            if name != "on_context_ready" {
                assert!(p.ends_with("String"), "{name}: every parameter is a String ({p})");
            }
        }
        names += 1;
    }
    assert!(names >= 30, "found {names} methods");
}

#[test]
fn the_registry_reads_both_sides_of_the_v2_demo() {
    let (mut b, root) = bridge("registry");
    let r = ok(&b.registry());
    let usdc = &r["tokens"][0];
    assert_eq!(usdc["symbol"], "dUSDC");
    let texts: Vec<&str> = usdc["denoms"].as_array().unwrap().iter().map(|d| d["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["100", "1,000", "10,000"]);
    // Relay-fee menu: 0.5% and 1% of each denomination (vault/DEPLOYMENTS.md).
    let menu: Vec<&str> = usdc["denoms"][0]["relay_fee_menu"].as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap()).collect();
    assert_eq!(menu, ["0.5", "1"]);
    assert_eq!(usdc["denoms"][0]["relay_fee_menu"][0]["pct"], "0.50%");
    assert_eq!(usdc["denoms"][0]["deposit_fee_text"], "none");
    assert_eq!(usdc["caps"]["deposit"]["cap_text"], "50,000");
    assert_eq!(usdc["denoms"][0]["lez_claims"], 2);
    assert_eq!(usdc["denoms"][0]["deposits"], 3);
    assert_eq!(usdc["release_delay_s"], 86_400);
    assert_eq!(r["tokens"][1]["denoms"][0]["text"], "0.01");
    assert_eq!(r["lez"]["float"], "80000000");
    assert_eq!(r["lez"]["claims_float_covers"], 4);
    assert_eq!(r["lez"]["cfg_id_matches"], true);
    assert_eq!(r["vault"]["cfg_id_matches"], true);
    assert_eq!(r["vault"]["exits_possible"], false);
    assert_eq!(r["vault"]["deposit_count"], 5);
    assert_eq!(r["attestation"]["anchor"], ANCHOR);
    assert_eq!(r["attestation"]["anchor_block"], 12_123_027);
    assert_eq!(r["sources"]["lez_network"], "local sequencer");
    assert_eq!(r["partial"], false, "{}", r["problems"]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_deposit_plan_uses_the_vaults_denominations() {
    let (mut b, root) = bridge("plan");
    let p = ok(&b.plan_deposit("dUSDC".into(), "1,250".into()));
    assert_eq!(p["bridged_text"], "1,200");
    assert_eq!(p["remainder_text"], "50");
    assert_eq!(p["pieces"].as_array().unwrap().len(), 3);
    assert_eq!(p["privacy"]["level"], "private");
    assert!(p["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap().contains("Only 1 deposit of 1,000")));
    assert!(err(&b.plan_deposit("DAI".into(), "1".into())).contains("not a token"));
    assert!(err(&b.plan_deposit("ETH".into(), "0.001".into())).contains("smallest amount the bridge moves is 0.01 ETH"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_deposit_request_keeps_its_secret_here() {
    let (mut b, root) = bridge("request");
    let r = ok(&b.make_deposit_request("dUSDC".into(), "0".into(), "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC".into()));
    let secret = b.store().load().unwrap()["deposits"][0]["secret"].as_str().unwrap().to_owned();
    assert_eq!(secret.len(), 66);
    let text = r.to_string();
    assert!(!text.contains(&secret[2..]), "the reply carries the secret");
    assert_eq!(r["commitment"], C_V100B);
    assert_eq!(r["account_kind"], "private");
    // The compare digits and words (words worked out with python3 hashlib, compare.rs's formula).
    assert_eq!((r["compare"]["first"].as_str(), r["compare"]["last"].as_str()), (Some("188c6f"), Some("00bacd")));
    assert_eq!(r["compare"]["words"], json!(["erode", "spare", "helmet", "welcome"]));
    assert_eq!(r["compare"]["words_text"], "erode \u{b7} spare \u{b7} helmet \u{b7} welcome");
    assert_eq!(r["steps"].as_array().unwrap().len(), 2, "approve, then deposit");
    assert!(r["steps"][1]["data"].as_str().unwrap().starts_with(&hex0x(&util::selector("deposit(address,uint32,bytes32)"))));
    assert!(r["eip681"].as_str().unwrap().starts_with("ethereum:0x8C8b2664De28e5287158db4DB65D448638871b74@11155111/deposit?"));
    assert!(r["qr"]["size"].as_u64().unwrap() >= 21);
    assert!(r["export_text"].as_str().unwrap().contains("Keep this computer's bridge data backed up"));
    assert_eq!(r["privacy"]["level"], "private");
    // A public account is refused by the plain method and needs the explicit one, confirmed.
    let p2 = "6NAoZKXE14LJGeeASmpzpwvsuDLUDB2r6v2a2dXa4f4f";
    assert!(err(&b.make_deposit_request("dUSDC".into(), "0".into(), p2.into())).contains("public account"));
    assert!(err(&b.make_public_deposit_request("dUSDC".into(), "0".into(), p2.into(), "false".into())).contains("confirm_weaker"));
    let p = ok(&b.make_public_deposit_request("dUSDC".into(), "0".into(), p2.into(), "true".into()));
    assert_eq!(p["privacy"]["level"], "exposed");
    // The secret is only in the 0600 store, and never in a log.
    let argv = std::fs::read_to_string(root.join("tmp/argv.log")).unwrap();
    assert!(argv.contains("--sequencer http://127.0.0.1:3250 commitment"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(b.store().path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(err(&b.make_deposit_request("dUSDC".into(), "7".into(), "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC".into())).contains("3 denominations"));
    let _ = std::fs::remove_dir_all(root);
}

fn wait_job(b: &mut Bridge, id: &str) -> Value {
    for _ in 0..2400 {
        let j = ok(&b.job(id.into()));
        if !matches!(j["state"].as_str(), Some("running" | "paused")) {
            return j;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("job {id} did not end");
}

#[test]
fn a_claim_is_planned_by_a_dry_run_and_runs_as_a_forced_dry_run() {
    let (mut b, root) = bridge("claim");
    place_material(&b);
    let d = ok(&b.import_deposit(json!({ "secret": format!("0x{}", "ab".repeat(32)), "account": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "token": "dUSDC", "denom_index": 0 }).to_string()));
    let id = d["id"].as_str().unwrap().to_owned();
    assert_eq!(id, "dep-188c6f3a5a40");
    assert!(d.get("secret").is_none());
    let list = ok(&b.deposits());
    let mine = &list["deposits"][0];
    assert_eq!(mine["leaf_index"], 1);
    assert_eq!(mine["block"], 12_122_994);
    assert_eq!(mine["anonymity_set"], 0, "2 other deposits, and others already made claims: {mine}");
    assert_eq!(mine["stage"], "waiting", "{mine}");
    assert_eq!(mine["timeline"].as_array().unwrap().len(), 5);
    assert!(!list.to_string().contains(&"ab".repeat(32)));

    let plan = ok(&b.claim_plan(id.clone()));
    assert_eq!(plan["ok"], true, "{plan}");
    assert_eq!(plan["recipient_kind"], "one_time");
    assert_eq!(plan["recipient"], "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT");
    assert_eq!(plan["sponsored"], true);
    assert_eq!(plan["root"], ROOT);
    assert_eq!(plan["proving"]["min_ram_gb"], 16);
    // Default plan keeps the random privacy delay on ("private") until claim_early is chosen.
    assert_eq!(plan["privacy"]["level"], "private");
    assert_eq!(plan["privacy"]["privacy_delay"]["active"], true);
    assert_eq!(plan["claim_early"], true);
    assert!(plan["claim_after"].as_u64().is_some());
    assert!(plan["privacy"]["notes"][0].as_str().unwrap().contains("No other deposits"));
    // The leaves written for the claim are the vault's own.
    let leaves = std::fs::read_to_string(b.data.join("material").join(format!("leaves-{}.txt", &ROOT[2..14]))).unwrap();
    assert_eq!(leaves, include_str!("../testdata/eth/leaves.txt"));

    // Revealing the recipient weakens privacy: refused without confirmation, named.
    let refused = err(&b.claim(id.clone(), r#"{"reveal_recipient":true}"#.into()));
    assert!(refused.contains("confirm_weaker") && refused.contains("by name"), "{refused}");
    let early = plan["claim_early"] == true;
    let job = ok(&b.claim(id.clone(), json!({ "claim_early": early, "confirm_weaker": early }).to_string()));
    assert_eq!(job["dry_run"], true);
    assert!(job["dry_run_forced"].as_str().unwrap().contains("dry run"));
    // One wallet job at a time.
    assert!(err(&b.claim(id.clone(), json!({ "claim_early": early, "confirm_weaker": early }).to_string())).contains("busy"));
    let end = wait_job(&mut b, job["id"].as_str().unwrap());
    assert_eq!(end["state"], "done", "{end}");
    assert_eq!(end["result"]["recipient"], "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT");
    let argv = std::fs::read_to_string(root.join("tmp/argv.log")).unwrap();
    let claim_line = argv.lines().filter(|l| l.contains("claim-attested")).last().unwrap();
    assert!(claim_line.starts_with("ARGV --sequencer http://127.0.0.1:3250 --dry-run claim-attested"), "{claim_line}");
    // A dry run does not mark the deposit claimed.
    assert_eq!(ok(&b.deposits())["deposits"][0]["stage"].as_str().map(|s| s != "claimed"), Some(true));
    let confirmed = ok(&b.claim(id, json!({ "reveal_recipient": true, "claim_early": early, "confirm_weaker": true }).to_string()));
    let end = wait_job(&mut b, confirmed["id"].as_str().unwrap());
    assert_eq!(end["result"]["recipient_kind"], "by_name");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn holdings_are_read_in_the_background_private_first() {
    let (mut b, root) = bridge("holdings");
    let h = ok(&b.holdings());
    assert_eq!(h["accounts"][0]["kind"], "private");
    assert_eq!(h["accounts"][0]["tokens"][0]["balance_text"], "100");
    assert_eq!(h["totals"][0]["balance_text"], "200");
    assert_eq!(h["stale"], false);
    let a = ok(&b.accounts());
    assert_eq!(a["accounts"][0]["kind"], "private");
    assert_eq!(a["suggested"], a["accounts"][0]["account"]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_redemption_plan_checks_the_recipient_and_says_the_vault_cannot_release() {
    let (mut b, root) = bridge("redeem");
    assert!(err(&b.plan_redeem("dUSDC".into(), "100".into(), "0x8C8b2664De28e5287158db4DB65D448638871b74".into(), "1".into())).contains("vault itself"));
    assert!(err(&b.plan_redeem("dUSDC".into(), "100".into(), "0x0000000000000000000000000000000000000000".into(), "1".into())).contains("zero address"));
    assert!(err(&b.plan_redeem("dUSDC".into(), "100".into(), "0x37a46E7334Dd061E0C7E2298247EE9278d0d321f".into(), "1".into())).contains("checksum"));
    assert!(err(&b.plan_redeem("dUSDC".into(), "1,000".into(), "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F".into(), "1".into())).contains("you hold 200 dUSDC"));
    let p = ok(&b.plan_redeem("dUSDC".into(), "200".into(), "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F".into(), "1".into()));
    assert_eq!(p["pieces"].as_array().unwrap().len(), 2);
    assert_eq!(p["pieces"][0]["from_kind"], "private");
    assert_eq!(p["pieces"][0]["relay_fee_text"], "0.5");
    assert_eq!(p["pieces"][0]["receive_text"], "99.5");
    assert_eq!(p["exits_possible"], false);
    assert!(p["blocked"].as_str().unwrap().contains("never release"));
    // One piece burns from the public account: that is named and needs confirmation.
    assert_eq!(p["privacy"]["level"], "exposed");
    assert!(!p.to_string().contains("\"secret\""));
    let stored = b.store().redeem(p["id"].as_str().unwrap()).unwrap();
    assert!(stored["pieces"][0]["secret"].as_str().is_some());
    assert!(err(&b.redeem(p["id"].as_str().unwrap().into(), "{}".into())).contains("confirm_weaker"));
    let job = ok(&b.redeem(p["id"].as_str().unwrap().into(), r#"{"confirm_weaker":true}"#.into()));
    let end = wait_job(&mut b, job["id"].as_str().unwrap());
    assert_eq!(end["state"], "done");
    assert_eq!(end["steps"], 2);
    let exits = ok(&b.exits());
    assert_eq!(exits["exits"][0]["stage"], "simulated");
    assert_eq!(exits["exits"][0]["release"]["available"], false);
    let rel = ok(&b.release(exits["exits"][0]["id"].as_str().unwrap().into(), "{}".into()));
    assert_eq!(rel["available"], false);
    assert!(rel["reason"].as_str().unwrap().contains("not built"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn admin_operations_run_as_dry_runs_and_ethereum_ops_are_available_as_plans() {
    let (mut b, root) = bridge("admin");
    let s = ok(&b.admin_status());
    // The wallet copy holds F, the v2 admin and freezer.
    assert_eq!(s["lez"]["this_wallet_is_admin"], true);
    assert!(s["ethereum"]["fee_recipient"].as_str().unwrap_or("").starts_with("0x"));
    assert!(s["ethereum"].get("admin_delay_s").is_some());
    assert!(s["ethereum"].get("reclaims_frozen").is_some());
    let ops = s["operations"].as_array().unwrap();
    assert!(ops.iter().any(|o| o["op"] == "eth_set_caps" && o["title"] == "Token caps" && o["available"] == true && o["from"] == "admin"));
    assert!(ops.iter().any(|o| o["op"] == "eth_freeze" && o["title"] == "Freeze token" && o["available"] == true && o["from"] == "freezer or admin"));
    assert!(ops.iter().any(|o| o["op"] == "eth_withdraw_fees" && o["title"] == "Withdraw fees" && o["available"] == true && o["from"] == "anyone"));
    assert!(ops.iter().any(|o| o["op"] == "eth_accept_admin" && o["title"] == "Accept admin" && o["available"] == true && o["from"] == "pending_admin"));
    assert!(ops.iter().any(|o| o["op"] == "freeze" && o["available"] == true));
    let eth_ops: Vec<&Value> = ops.iter().filter(|o| o["side"] == "ethereum").collect();
    assert_eq!(eth_ops.len(), admin_eth::ALL_OPS.len());
    for o in eth_ops {
        let op = o["op"].as_str().unwrap();
        assert_eq!(o["title"].as_str(), admin_eth::action_title(op), "admin_status title mismatch for {op}");
    }
    // Old callers passing eth_* to admin_action validate and delegate to admin_eth_plan.
    assert!(err(&b.admin_action(r#"{"op":"eth_set_caps"}"#.into())).contains("token"));
    assert!(err(&b.admin_action(r#"{"op":"freeze"}"#.into())).contains("minting, burning or both"));
    let j = ok(&b.admin_action(r#"{"op":"freeze","mint":true,"token":"dUSDC"}"#.into()));
    assert_eq!(j["dry_run"], true);
    wait_job(&mut b, j["id"].as_str().unwrap());
    let argv = std::fs::read_to_string(root.join("tmp/argv.log")).unwrap();
    assert!(argv.contains("--dry-run freeze --bridge JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7 --by 6iArKUXxhUJqS7kCaPNhwMWt3ro71PDyBj7jwAyE2VQV --eth-token 0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e --mint"), "{argv}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn settings_are_checked_and_a_remote_sequencer_keeps_wallet_reads_off() {
    let (mut b, root) = bridge("settings");
    assert!(err(&b.set_sequencer("127.0.0.1:3250".into())).contains("http"));
    let s = ok(&b.set_sequencer("https://testnet.example.org".into()));
    assert_eq!(s["loopback"], false);
    assert!(err(&b.accounts()).contains("only talks to a sequencer on this computer"));
    ok(&b.set_sequencer("http://127.0.0.1:3250".into()));
    assert!(err(&b.set_eth_rpc("sepolia".into(), "https://x".into())).contains("number"));
    assert!(err(&b.set_eth_source("infura".into())).contains("rpc or logos_module"));
    let c = ok(&b.config());
    assert_eq!(c["proving"]["enabled"], false);
    assert_eq!(c["ready"]["cli"], true);
    assert_eq!(c["lez_network"], "local sequencer");
    assert!(err(&b.use_deployment("{\"name\":1}".into())).contains("deployment"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn logos_eth_module_reports_not_loaded_when_missing_and_caches_verified_proxy_once_per_config_load() {
    let (mut b, root) = bridge("ethsource");
    b.eth_override = None;
    let sw = ok(&b.set_eth_source("logos_module".into()));
    assert!(sw["note"].is_null(), "wired logos_module must not return an 'unwired' note: {sw}");

    // Default test transport is unloaded: registry and eth_module_status both say so plainly.
    let r = ok(&b.registry());
    assert_eq!(r["partial"], true);
    assert!(r["problems"].to_string().contains("isn't loaded in Basecamp"), "{r}");
    let st = ok(&b.eth_module_status());
    assert_eq!(st["loaded"], false);
    assert_eq!(st["status"], "not_loaded");
    assert!(st["error"].as_str().unwrap().contains("eth_rpc_module"), "{st}");

    // Wire a counting stand-in transport and verify verified_proxy_status is read ONCE per config load,
    // not on every eth_for / RPC call.
    struct CountingEthModule {
        vp_calls: std::sync::atomic::AtomicUsize,
        vp_on: std::sync::atomic::AtomicBool,
        pruned_proof: std::sync::atomic::AtomicBool,
    }
    impl eth::EthModuleTransport for CountingEthModule {
        fn raw_rpc(&self, _chain_id: u64, method: &str, _params: &Value) -> Result<Value, eth::EthModuleFail> {
            match method {
                "eth_chainId" => Ok(json!("0xaa36a7")),
                "eth_getProof" => {
                    if self.pruned_proof.load(std::sync::atomic::Ordering::SeqCst) {
                        Err(eth::EthModuleFail::Rpc {
                            code: Some(-32000),
                            message: "distance to target block exceeds maximum proof window".into(),
                        })
                    } else {
                        Ok(json!({ "accountProof": ["0x01"], "storageProof": [] }))
                    }
                }
                _ => Ok(json!("0x0")),
            }
        }
        fn call_module(&self, method: &str, _args: &Value) -> Result<Value, eth::EthModuleFail> {
            match method {
                "config_status" => Ok(json!({
                    "ok": true,
                    "state": "configured",
                    "chains": [{ "chainId": 11_155_111, "enabled": true, "state": "configured" }]
                })),
                "verified_proxy_status" => {
                    self.vp_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let on = self.vp_on.load(std::sync::atomic::Ordering::SeqCst);
                    Ok(json!({
                        "ok": true,
                        "chainId": 11_155_111,
                        "mode": if on { "required" } else { "off" },
                        "state": if on { "ready" } else { "disabled" },
                        "usable": on,
                        "blocking": false,
                        "message": "",
                    }))
                }
                "block_number" => Ok(json!("0xbd332d")),
                _ => Err(eth::EthModuleFail::NotLoaded),
            }
        }
    }

    let transport = std::sync::Arc::new(CountingEthModule {
        vp_calls: std::sync::atomic::AtomicUsize::new(0),
        vp_on: std::sync::atomic::AtomicBool::new(false),
        pruned_proof: std::sync::atomic::AtomicBool::new(false),
    });
    b.relayed.eth_module_transport = Some(transport.clone());
    // config() clears the cached verified-proxy status so the next read queries it once.
    let cfg = ok(&b.config());
    assert!(cfg["features"].as_array().unwrap().iter().any(|f| f == "eth_module_status"));

    {
        let e1 = b.eth_for(11_155_111).unwrap();
        assert_eq!(e1.describe(), "Logos Ethereum module (verified proxy off)");
        assert_eq!(e1.chain_id().unwrap(), 11_155_111);
        let e2 = b.eth_for(11_155_111).unwrap();
        assert_eq!(e2.describe(), "Logos Ethereum module (verified proxy off)");
        assert_eq!(e2.chain_id().unwrap(), 11_155_111);
    }
    assert_eq!(
        transport.vp_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "verified_proxy_status must be read once per config load, not per call"
    );

    // Next config() load picks up a change to verified proxy on, again reading once.
    transport.vp_on.store(true, std::sync::atomic::Ordering::SeqCst);
    ok(&b.config());
    {
        let e3 = b.eth_for(11_155_111).unwrap();
        assert_eq!(e3.describe(), "Logos Ethereum module (verified proxy on)");
        let _ = b.eth_for(11_155_111).unwrap();
    }
    assert_eq!(transport.vp_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    // eth_module_status() reads live status including head block and verified proxy on.
    let st_ready = ok(&b.eth_module_status());
    assert_eq!(st_ready["loaded"], true);
    assert_eq!(st_ready["chain_configured"], true);
    assert_eq!(st_ready["verified_proxy"], true);
    assert_eq!(st_ready["head_block"], 0xbd332d);
    assert_eq!(st_ready["status"], "ready");

    // proof_eth_for stays on LogosEthModule even with no eth_proof_rpc configured (never silently falls back).
    b.cfg.eth_proof_rpc.clear();
    let (proof_src, proof_desc) = b.proof_eth_for(11_155_111).unwrap();
    assert_eq!(proof_desc, "Logos Ethereum module (verified proxy on)");
    assert!(proof_src.get_proof(&[0x11; 20], &[[0u8; 32]], 12_000_000).is_ok());

    // When the module's provider is pruned, get_proof fails plainly and points at the proof RPC setting.
    transport.pruned_proof.store(true, std::sync::atomic::Ordering::SeqCst);
    let pruned_err = proof_src.get_proof(&[0x11; 20], &[[0u8; 32]], 12_000_000).unwrap_err();
    assert!(pruned_err.contains("historical state"), "{pruned_err}");
    assert!(pruned_err.contains("RPC for storage proofs"), "{pruned_err}");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn logos_eth_module_init_defaults_lifecycle_across_bridge_reads_source_switch_not_loaded_and_status() {
    #[derive(Clone, Copy)]
    enum InitMode {
        AppliedTrue,
        AppliedFalse,
        Error,
    }

    struct RecordingBridgeEth {
        calls: std::sync::Mutex<Vec<(String, Value)>>,
        loaded: std::sync::atomic::AtomicBool,
        seeded: std::sync::atomic::AtomicBool,
        init_mode: std::sync::Mutex<InitMode>,
    }

    impl RecordingBridgeEth {
        fn new() -> Self {
            Self {
                calls: std::sync::Mutex::new(Vec::new()),
                loaded: std::sync::atomic::AtomicBool::new(true),
                seeded: std::sync::atomic::AtomicBool::new(false),
                init_mode: std::sync::Mutex::new(InitMode::AppliedTrue),
            }
        }

        fn take_calls(&self) -> Vec<(String, Value)> {
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    impl eth::EthModuleTransport for RecordingBridgeEth {
        fn raw_rpc(&self, chain_id: u64, method: &str, params: &Value) -> Result<Value, eth::EthModuleFail> {
            self.calls.lock().unwrap().push((format!("raw_rpc:{method}"), params.clone()));
            if !self.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(eth::EthModuleFail::NotLoaded);
            }
            if !self.seeded.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(eth::EthModuleFail::UnknownChain {
                    chain_id: Some(chain_id),
                    message: format!("no configuration for chain {chain_id}"),
                });
            }
            match method {
                "eth_chainId" => Ok(json!("0xaa36a7")),
                "eth_getProof" => Ok(json!({ "accountProof": ["0x01"], "storageProof": [] })),
                _ => Ok(json!("0x0")),
            }
        }

        fn call_module(&self, method: &str, args: &Value) -> Result<Value, eth::EthModuleFail> {
            self.calls.lock().unwrap().push((method.to_owned(), args.clone()));
            if !self.loaded.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(eth::EthModuleFail::NotLoaded);
            }
            match method {
                "init_defaults" => match *self.init_mode.lock().unwrap() {
                    InitMode::AppliedTrue => {
                        self.seeded.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(json!({ "ok": true, "applied": true, "seeded": { "11155111": ["*"] } }))
                    }
                    InitMode::AppliedFalse => {
                        self.seeded.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(json!({ "ok": true, "applied": false, "seeded": {} }))
                    }
                    InitMode::Error => Err(eth::EthModuleFail::Upstream {
                        code: Some("init_error".into()),
                        message: "could not write config".into(),
                    }),
                },
                "config_status" => {
                    if self.seeded.load(std::sync::atomic::Ordering::SeqCst) {
                        Ok(json!({
                            "ok": true,
                            "state": "configured",
                            "chains": [{ "chainId": 11_155_111, "enabled": true, "state": "configured" }]
                        }))
                    } else {
                        Ok(json!({ "ok": true, "state": "unconfigured", "chains": [] }))
                    }
                }
                "verified_proxy_status" => Ok(json!({
                    "ok": true,
                    "chainId": 11_155_111,
                    "mode": "off",
                    "state": "disabled",
                    "usable": false,
                    "blocking": false,
                    "message": "",
                })),
                "block_number" => {
                    if self.seeded.load(std::sync::atomic::Ordering::SeqCst) {
                        Ok(json!("0xbd332d"))
                    } else {
                        Err(eth::EthModuleFail::UnknownChain {
                            chain_id: Some(11_155_111),
                            message: "no configuration for chain 11155111".into(),
                        })
                    }
                }
                _ => Err(eth::EthModuleFail::NotLoaded),
            }
        }
    }

    let (mut b, root) = bridge("eth_init_defaults");
    b.eth_override = None;
    let t = std::sync::Arc::new(RecordingBridgeEth::new());
    b.relayed.eth_module_transport = Some(t.clone());
    ok(&b.set_eth_source("logos_module".into()));

    // 1) eth_module_status() calls init_defaults first, so a fresh install reports ready.
    let st = ok(&b.eth_module_status());
    assert_eq!(st["status"], "ready", "{st}");
    assert_eq!(st["chain_configured"], true);
    assert_eq!(st["head_block"], 0xbd332d);
    let calls1 = t.take_calls();
    assert_eq!(calls1[0], ("init_defaults".to_owned(), json!([])));
    assert_eq!(calls1[1].0, "config_status");
    assert_eq!(calls1.iter().filter(|(m, _)| m == "init_defaults").count(), 1);

    // Many subsequent reads through Bridge share the same process-wide done mark (no extra init_defaults).
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    assert!(b.proof_eth_for(11_155_111).unwrap().0.get_proof(&[0x11; 20], &[[0u8; 32]], 12_000_000).is_ok());
    let _ = ok(&b.eth_module_status());
    let calls2 = t.take_calls();
    assert_eq!(calls2.iter().filter(|(m, _)| m == "init_defaults").count(), 0, "{calls2:?}");

    // 2) Switching eth_source to rpc and back to logos_module runs init_defaults again once.
    ok(&b.set_eth_source("rpc".into()));
    ok(&b.set_eth_source("logos_module".into()));
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    let calls3 = t.take_calls();
    assert_eq!(calls3[0], ("init_defaults".to_owned(), json!([])));
    assert_eq!(calls3.iter().filter(|(m, _)| m == "init_defaults").count(), 1, "{calls3:?}");

    // 3) After a call fails with NotLoaded, once loaded again init_defaults runs first before the read.
    t.loaded.store(false, std::sync::atomic::Ordering::SeqCst);
    t.seeded.store(false, std::sync::atomic::Ordering::SeqCst);
    let not_loaded_err = b.eth_for(11_155_111).unwrap().chain_id().unwrap_err();
    assert_eq!(not_loaded_err, eth::LOGOS_ETH_NOT_LOADED);
    t.take_calls();

    t.loaded.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    let calls4 = t.take_calls();
    assert_eq!(calls4[0], ("init_defaults".to_owned(), json!([])));
    assert_eq!(calls4.iter().filter(|(m, _)| m == "init_defaults").count(), 1, "{calls4:?}");

    // 4) applied: false still lets the read run and marks done.
    *t.init_mode.lock().unwrap() = InitMode::AppliedFalse;
    ok(&b.set_eth_source("logos_module".into()));
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    let calls5 = t.take_calls();
    assert_eq!(calls5[0], ("init_defaults".to_owned(), json!([])));
    assert_eq!(calls5.iter().filter(|(m, _)| m == "init_defaults").count(), 1, "{calls5:?}");

    // 5) An init_defaults error still lets the read run and succeed.
    *t.init_mode.lock().unwrap() = InitMode::Error;
    ok(&b.set_eth_source("logos_module".into()));
    assert_eq!(b.eth_for(11_155_111).unwrap().chain_id().unwrap(), 11_155_111);
    let calls6 = t.take_calls();
    assert_eq!(calls6[0], ("init_defaults".to_owned(), json!([])));
    assert!(calls6.iter().any(|(m, _)| m == "raw_rpc:eth_chainId"), "{calls6:?}");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn fixture_mode_serves_recorded_replies() {
    let (mut b, root) = bridge("fixtures");
    let dir = root.join("fx");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("registry.json"), r#"{"success":true,"value":{"recorded":1},"error":null}"#).unwrap();
    ok(&b.set_fixtures(dir.display().to_string()));
    let r = parsed(&b.registry());
    assert_eq!(r["fixture"], true);
    assert_eq!(r["value"]["recorded"], 1);
    assert!(parsed(&b.deposits())["error"].as_str().unwrap().contains("no recorded reply"));
    // The privacy report and settings are never recorded.
    assert_eq!(ok(&b.privacy_report(r#"{"flow":"claim"}"#.into()))["level"], "private");
    ok(&b.set_fixtures(String::new()));
    assert!(parsed(&b.registry()).get("fixture").is_none());
    let _ = std::fs::remove_dir_all(root);
}

/// Records the Sepolia answers the tests replay. Run on a machine with network:
/// `cargo test record_sepolia_replay -- --ignored`.
#[test]
#[ignore]
fn record_sepolia_replay() {
    let d = config::sepolia_demo_v2();
    let rpc = JsonRpc::new(config::DEFAULT_SEPOLIA_RPC);
    let mut out = serde_json::Map::new();
    let tokens: Vec<[u8; 20]> = d.tokens.iter().map(|t| t.eth_token).collect();
    let mut calls: Vec<Vec<u8>> = vault::registry_calls(&tokens, &[3, 3]).into_iter().map(|(_, c)| c).collect();
    calls.push(eth::calldata("depositCount()", &[]));
    for c in calls {
        let r = rpc.call(&d.vault, &c).expect("eth_call");
        out.insert(format!("call:{}", hex0x(&c)), Value::from(hex0x(&r)));
    }
    let blk = |b: &eth::BlockInfo| json!({ "number": b.number, "hash": b.hash, "timestamp": b.timestamp });
    let latest = rpc.block("latest").unwrap();
    out.insert("block:latest".into(), blk(&latest));
    out.insert("block:finalized".into(), blk(&rpc.block("finalized").unwrap()));
    let a = rpc.block_by_hash(ANCHOR).unwrap().expect("anchor block");
    out.insert(format!("hash:{ANCHOR}"), blk(&a));
    let logs = rpc.logs(&d.vault, &eth::deposit_topic(), d.vault_create_block, latest.number).unwrap();
    for l in &logs {
        let n = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
        out.insert(format!("block:0x{n:x}"), blk(&rpc.block(&format!("0x{n:x}")).unwrap()));
    }
    out.insert("logs".into(), Value::Array(logs));
    for a in ["0x37a46e7334dd061e0c7e2298247ee9278d0d321f", "0x8c8b2664de28e5287158db4db65d448638871b74"] {
        out.insert(format!("code:{a}"), Value::from(rpc.code_len(&util::eth_address(a).unwrap()).unwrap()));
    }
    out.insert("recorded_at".into(), Value::from(now_ms()));
    std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/eth/replay.json"), serde_json::to_string_pretty(&Value::Object(out)).unwrap()).unwrap();
}

/// Records the mini-app's fixtures: every reply comes from this module's own code against the
/// real local sequencer (read-only calls and dry runs through the real `lez-bridge` binary, on a
/// copy of the v2 demo wallet) and the real Sepolia vault (read-only RPC). Nothing is proven or
/// sent. Driven by environment variables (see modules/tools/record-fixtures.sh).
#[test]
#[ignore]
fn record_v2_fixtures() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let out = PathBuf::from(var("FIXTURE_OUT"));
    let data = PathBuf::from(var("FIXTURE_DATA"));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&out).unwrap();
    let mut cfg = Config::default();
    cfg.deployment = config::sepolia_demo_v2();
    cfg.wallet = "cli".into();
    cfg.cli = Some(var("LEZ_BRIDGE_CLI"));
    cfg.wallet_dir = Some(var("FIXTURE_WALLET"));
    cfg.tmp_dir = Some(var("FIXTURE_TMP"));
    let mut b = Bridge { data: data.clone(), cfg, fixtures: None, registry_cache: None, eth_override: None, relayed: Default::default() };
    // The frozen storage proof and header of the v2 claims (same anchor and root).
    let mdir = data.join("material").join(format!("{}-{}", &ANCHOR[2..14], &ROOT[2..14]));
    std::fs::create_dir_all(&mdir).unwrap();
    for f in ["eth_getProof.json", "header.rlp.hex", "block_number"] {
        std::fs::copy(PathBuf::from(var("MATERIAL_DIR")).join(f), mdir.join(f)).unwrap();
    }
    let secrets: HashMap<String, String> = std::fs::read_to_string(var("SECRETS_ENV"))
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
        .collect();
    let save = |name: &str, reply: &str| {
        let v = parsed(reply);
        std::fs::write(out.join(format!("{name}.json")), serde_json::to_string_pretty(&v).unwrap()).unwrap();
        println!("{name}: success {}", v["success"]);
        v
    };
    let v2 = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    save("config", &b.config());
    save("registry", &b.registry());
    save("accounts", &b.accounts());
    let mut h = parsed(&b.holdings());
    for _ in 0..60 {
        if h["value"].get("reading").is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        h = parsed(&b.holdings());
    }
    save("holdings", &h.to_string());
    save("plan_deposit", &b.plan_deposit("dUSDC".into(), "1,250".into()));
    for (key, token, idx) in [("K_V100A", "dUSDC", 0), ("K_V100B", "dUSDC", 0), ("K_V1000", "dUSDC", 1), ("K_VETH", "ETH", 0)] {
        let r = parsed(&b.import_deposit(json!({ "secret": secrets[key], "account": v2, "token": token, "denom_index": idx }).to_string()));
        assert_eq!(r["success"], true, "{r}");
    }
    save("make_deposit_request", &b.make_deposit_request("dUSDC".into(), "0".into(), v2.into()));
    let deps = parsed(&b.deposits());
    let id_of = |leaf: u64| deps["value"]["deposits"].as_array().unwrap().iter().find(|d| d["leaf_index"] == leaf).unwrap()["id"].as_str().unwrap().to_owned();
    save("claim_plan", &b.claim_plan(id_of(1)));
    save("claim_plan__claimed", &b.claim_plan(id_of(0)));
    // After the dry runs: leaf 0 is now known to be claimed.
    save("deposits", &b.deposits());
    let job = save("claim", &b.claim(id_of(1), "{}".into()));
    let jid = job["value"]["id"].as_str().unwrap().to_owned();
    let mut j = parsed(&b.job(jid.clone()));
    for _ in 0..120 {
        if !matches!(j["value"]["state"].as_str(), Some("running")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        j = parsed(&b.job(jid.clone()));
    }
    save("job", &j.to_string());
    let plan = save("plan_redeem", &b.plan_redeem("dUSDC".into(), "100".into(), "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F".into(), "1".into()));
    let pid = plan["value"]["id"].as_str().unwrap().to_owned();
    let rj = save("redeem", &b.redeem(pid, r#"{"confirm_weaker":true}"#.into()));
    let rid = rj["value"]["id"].as_str().unwrap_or_default().to_owned();
    for _ in 0..120 {
        if parsed(&b.job(rid.clone()))["value"]["state"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    save("job__redeem", &b.job(rid));
    save("jobs", &b.jobs());
    let exits = save("exits", &b.exits());
    let eid = exits["value"]["exits"][0]["id"].as_str().unwrap_or("none").to_owned();
    save("release", &b.release(eid, "{}".into()));
    save("recover", &b.recover(v2.into(), "20".into()));
    save("admin_status", &b.admin_status());
    for (name, choices) in [
        ("deposit", json!({ "flow": "deposit" })),
        ("deposit__public_account", json!({ "flow": "deposit", "public_account": true })),
        ("claim", json!({ "flow": "claim" })),
        ("claim__reveal_recipient", json!({ "flow": "claim", "reveal_recipient": true })),
        ("claim__claim_early", json!({ "flow": "claim", "claim_early": true })),
        ("claim__claim_early__reveal_recipient", json!({ "flow": "claim", "claim_early": true, "reveal_recipient": true })),
        ("redeem", json!({ "flow": "redeem" })),
        ("redeem__self_relay", json!({ "flow": "redeem", "self_relay": true })),
    ] {
        save(&format!("privacy_report__{name}"), &b.privacy_report(choices.to_string()));
    }
    // No secret in any recorded file.
    for entry in std::fs::read_dir(&out).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap().to_ascii_lowercase();
        for (k, v) in &secrets {
            if k.starts_with("K_") {
                assert!(!text.contains(v.trim_start_matches("0x").to_ascii_lowercase().as_str()), "a fixture holds secret {k}");
            }
        }
    }
}

/// The cancel path and the timings, against the REAL binary on the real local chain (dry runs
/// only, wallet copy): a claim job is started through a wrapper that waits before running the
/// real CLI, cancelled, and checked: state, process group, wallet unchanged. Driven by the
/// same variables as `record_v2_fixtures` (modules/tools/real-cancel.sh).
#[test]
#[ignore]
fn real_cli_cancel_and_timings() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let data = PathBuf::from(var("FIXTURE_DATA"));
    let _ = std::fs::remove_dir_all(&data);
    let tmp = PathBuf::from(var("FIXTURE_TMP"));
    std::fs::create_dir_all(&tmp).unwrap();
    let wrapper = tmp.join("lez-bridge-slow");
    std::fs::write(&wrapper, format!("#!/bin/sh\n[ -e \"$TMPDIR/slow\" ] && sleep 30\nexec {} \"$@\"\n", var("LEZ_BRIDGE_CLI"))).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = Config::default();
    cfg.deployment = config::sepolia_demo_v2();
    cfg.wallet = "cli".into();
    cfg.cli = Some(wrapper.display().to_string());
    cfg.wallet_dir = Some(var("FIXTURE_WALLET"));
    cfg.tmp_dir = Some(tmp.display().to_string());
    let mut b = Bridge { data: data.clone(), cfg, fixtures: None, registry_cache: None, eth_override: None, relayed: Default::default() };
    let mdir = data.join("material").join(format!("{}-{}", &ANCHOR[2..14], &ROOT[2..14]));
    std::fs::create_dir_all(&mdir).unwrap();
    for f in ["eth_getProof.json", "header.rlp.hex", "block_number"] {
        std::fs::copy(PathBuf::from(var("MATERIAL_DIR")).join(f), mdir.join(f)).unwrap();
    }
    let secrets: HashMap<String, String> = std::fs::read_to_string(var("SECRETS_ENV"))
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('=').map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned())))
        .collect();
    let timed = |name: &str, f: &mut dyn FnMut() -> String| {
        let t = std::time::Instant::now();
        let r = f();
        println!("TIMING {name}: {:.1} s", t.elapsed().as_secs_f64());
        r
    };
    ok(&timed("registry (cold)", &mut || b.registry()));
    b.registry_cache = None;
    ok(&timed("registry (cold again)", &mut || b.registry()));
    let d = ok(&b.import_deposit(json!({ "secret": secrets["K_V100B"], "account": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "token": "dUSDC", "denom_index": 0 }).to_string()));
    let id = d["id"].as_str().unwrap().to_owned();
    ok(&timed("deposits", &mut || b.deposits()));
    let plan = ok(&timed("claim_plan", &mut || b.claim_plan(id.clone())));
    let h = ok(&timed("holdings (first read, waits up to 12 s)", &mut || b.holdings()));
    println!("holdings first answer: reading {}", h.get("reading").is_some());
    // Let the background balances read finish before the job (they would refuse each other).
    for _ in 0..120 {
        if !refreshing(&data) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let wallet = PathBuf::from(var("FIXTURE_WALLET"));
    let sum = || {
        let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(&wallet)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap()))
            .collect();
        files.sort();
        util::sha256(&files.iter().flat_map(|(n, b)| [n.as_bytes(), b.as_slice()]).collect::<Vec<_>>())
    };
    let before = sum();
    std::fs::write(tmp.join("slow"), "").unwrap();
    let early = plan["claim_early"] == true;
    let job = ok(&b.claim(id.clone(), json!({ "claim_early": early, "confirm_weaker": early }).to_string()));
    let jid = job["id"].as_str().unwrap().to_owned();
    std::thread::sleep(std::time::Duration::from_secs(2));
    let pgid = util::read_json(&data.join("jobs").join(format!("{jid}.json"))).unwrap()["pgid"].as_u64().unwrap();
    assert!(!jobs::group_members(pgid).is_empty(), "the job runs");
    println!("cancel: {}", ok(&b.cancel_job(jid.clone())));
    let mut state = Value::Null;
    for _ in 0..40 {
        state = ok(&b.job(jid.clone()));
        if state["state"] == "cancelled" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(state["state"], "cancelled", "{state}");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(jobs::group_members(pgid).is_empty(), "processes left in group {pgid}");
    assert_eq!(sum(), before, "the wallet copy changed");
    let _ = std::fs::remove_file(tmp.join("slow"));
    let k = secrets["K_V100B"].trim_start_matches("0x").to_ascii_lowercase();
    for e in std::fs::read_dir(data.join("jobs")).unwrap() {
        assert!(!std::fs::read_to_string(e.unwrap().path()).unwrap().to_ascii_lowercase().contains(&k), "a job file holds the secret");
    }
    println!("CANCEL OK: job {jid} cancelled, group {pgid} empty, wallet unchanged");
}

/// v4 releases by proof: once listed (public-demo/v4/apply-v4-entries.py), the release words are its own
/// and say neither that it never pays out nor that the outbound proof is not built.
#[test]
fn the_v4_vault_says_it_releases_by_proof() {
    let Some(d) = config::builtin("bridge-test-network-v4") else { return };
    assert_eq!(d.release, "proof");
    let r = release_unavailable(true, &d);
    assert_eq!(r["available"], false);
    assert_eq!(r["reason"], d.release_note.as_str());
    assert_eq!(r["detail"], d.release_detail.as_str());
    for text in [r["reason"].as_str().unwrap(), r["what_happens_next"].as_str().unwrap()] {
        let t = text.to_lowercase();
        assert!(!t.contains("never") && !t.contains("not built") && !t.contains("can't pay"), "{text}");
    }
    assert!(r["what_happens_next"].as_str().unwrap().contains("proved update"));
}

/// The v3 vault can't pay out (its outbound state was deployed at zero, vault/DEPLOYMENTS.md): the
/// release, exits and redeem words say so from deployments.json, without "never"/"ever" and
/// without the operator-attested claim; v2 keeps its placeholder-image words.
#[test]
fn the_v3_vault_says_it_cannot_pay_out_and_claims_no_operator_release() {
    let d = config::builtin("bridge-test-network-v3").unwrap();
    assert_eq!((d.name.as_str(), d.release.as_str()), ("bridge-test-network-v3", "never"));
    let r = release_unavailable(true, &d);
    assert_eq!(r["available"], false);
    assert_eq!(r["reason"], d.release_note.as_str());
    assert_eq!(r["vault_note"], d.release_note.as_str());
    assert_eq!(r["detail"], d.release_detail.as_str());
    assert_eq!(no_release_line(&d), d.release_note);
    for text in [r["reason"].as_str().unwrap(), r["what_happens_next"].as_str().unwrap(), r["detail"].as_str().unwrap()] {
        let t = text.to_lowercase();
        assert!(!t.contains("ever") && !t.contains("operator") && !t.contains("attest"), "{text}");
    }
    let v2 = config::builtin("bridge-test-network").unwrap();
    assert!(release_unavailable(false, &v2)["vault_note"].as_str().unwrap().contains("placeholder"));
    assert!(no_release_line(&v2).contains("placeholder"));
    // config().notices.release carries the same words for the default deployment.
    let (mut b, root) = bridge("v3-words");
    b.cfg.deployment = d.clone();
    let c: Value = serde_json::from_str(&b.config()).unwrap();
    assert_eq!(c["value"]["notices"]["release"]["text"], d.release_note.as_str(), "{c}");
    assert_eq!(c["value"]["notices"]["release"]["detail"], d.release_detail.as_str());
    b.cfg.deployment = v2;
    let c: Value = serde_json::from_str(&b.config()).unwrap();
    assert!(c["value"]["notices"]["release"].is_null());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deployments_have_plain_labels() {
    assert_eq!(config::plain_label("bridge-test-network"), "bridge v2");
    assert_eq!(config::plain_label("bridge-test-network-v3"), "bridge v3");
    assert_eq!(config::plain_label("bridge-test-network-v4"), "bridge v4");
    assert_eq!(config::plain_label("bridge-test-network-v5"), "bridge v5");
    assert_eq!(config::plain_label("sepolia-v9"), "bridge v9");
    assert_eq!(config::plain_label("sepolia-demo-v2"), "local demo bridge v2");
    assert_eq!(config::plain_label("my-local-chain"), "my-local-chain");
    for name in config::builtin_names() {
        let label = config::plain_label(&name);
        assert!(!label.is_empty(), "built-in {name} has an empty plain_label");
        assert_ne!(label, name, "built-in {name} must have a plain label, not its raw id");
        assert!(!label.contains('-'), "built-in {name} plain label should be plain words, not a slug: {label}");
    }
}

#[test]
fn deposits_without_attestation_say_so_and_read_each_deposit_from_its_own_deployment() {
    // Active deployment is v5 (no attestation), stored deposit was made on v4 (different vault).
    struct VaultSplit {
        v4_vault: [u8; 20],
        v4_log: Value,
    }
    impl EthSource for VaultSplit {
        fn describe(&self) -> String { "vault-split".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let mut word = vec![0u8; 32];
            if data == eth::calldata("depositCount()", &[]) && *to == self.v4_vault {
                word[31] = 1;
            }
            Ok(word)
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let n = match tag { "latest" => 12_200_100, "finalized" => 12_200_000, _ => 12_199_900 };
            Ok(eth::BlockInfo { number: n, hash: format!("0x{}", "11".repeat(32)), timestamp: 1_794_600_000 })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
        fn logs(&self, addr: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
            Ok(if *addr == self.v4_vault { vec![self.v4_log.clone()] } else { vec![] })
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }
    let v5 = config::builtin("bridge-test-network-v5").unwrap();
    let v4 = config::builtin("bridge-test-network-v4").unwrap();
    assert!(v5.attest_program.is_empty() && v4.attest_program.is_empty());
    let comm = [0x42u8; 32];
    let mut data = Vec::new();
    data.extend_from_slice(&wallet::u256(0));
    data.extend_from_slice(&comm);
    data.extend_from_slice(&wallet::u256(0));
    data.extend_from_slice(&util::sha256(&[b"root", &0u64.to_be_bytes()]));
    let v4_log = json!({
        "address": eth::addr_hex(&v4.vault), "blockNumber": "0xba25bc",
        "transactionHash": format!("0x{}", "88".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), format!("0x{}", "00".repeat(32))],
        "data": hex0x(&data), "removed": false,
    });
    let (mut b, root) = bridge("r2-no-attest");
    b.cfg.deployment = v5;
    b.eth_override = Some(Box::new(VaultSplit { v4_vault: v4.vault, v4_log }));
    let mut stored = store::new_deposit(
        &eth::addr_hex(&[0u8; 20]), "ETH", 0, 10_000_000_000_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "private", &hex0x(&comm), "", "wallet",
    );
    stored["deployment"] = Value::from(v4.name.clone());
    stored["vault"] = Value::from(util::checksum_address(&v4.vault));
    stored["chain_id"] = Value::from(v4.chain_id);
    b.store().put_deposit(stored).unwrap();
    let res = ok(&b.deposits());
    assert_eq!(res["has_attestation"], false);
    let dep = &res["deposits"][0];
    // Read from v4's vault (not v5's empty vault), so it is finalized rather than requested.
    assert_eq!(dep["stage"], "finalized", "{dep}");
    assert_eq!(dep["has_attestation"], false);
    assert_eq!(dep["deployment"]["id"], v4.name);
    assert_eq!(dep["anonymity_set"], 0, "my own deposit hides nothing");
    let st = dep["stage_text"].as_str().unwrap();
    assert!(!st.contains("waiting for the attestation"), "{st}");
    assert!(st.contains("made on bridge v4, which is closed: ") && !st.contains("Settings"), "{st}");
    let anchor_step = dep["timeline"].as_array().unwrap().iter().find(|s| s["step"] == "anchored").unwrap();
    assert!(!anchor_step["detail"].as_str().unwrap().contains("waits for the next attestation update"), "{anchor_step}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn plan_deposit_includes_the_desk_fee_on_desk_deployments() {
    struct DeskReplay {
        inner: Replay,
        desk: [u8; 20],
        fail_quote: bool,
        fail_fee_bps: bool,
        fee_bps: u64,
    }
    impl EthSource for DeskReplay {
        fn describe(&self) -> String { "desk-replay".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            if *to == self.desk {
                if data == eth::calldata("feeBps()", &[]) {
                    if self.fail_fee_bps {
                        return Err("desk feeBps unreachable".into());
                    }
                    return Ok(wallet::u256(u128::from(self.fee_bps)).to_vec());
                }
                if self.fail_quote {
                    return Err("desk unreachable".into());
                }
                // quote(address,uint32) -> (denom, vaultFee=0, bridgeFee=fee_bps, total)
                if data.len() >= 4 + 64 {
                    let idx = u32::from_be_bytes(data[4 + 60..4 + 64].try_into().unwrap());
                    let denom: u128 = match idx { 0 => 100_000_000, 1 => 1_000_000_000, _ => 10_000_000_000 };
                    let bf = denom * u128::from(self.fee_bps) / 10_000;
                    let mut out = Vec::with_capacity(128);
                    out.extend_from_slice(&wallet::u256(denom));
                    out.extend_from_slice(&wallet::u256(0));
                    out.extend_from_slice(&wallet::u256(bf));
                    out.extend_from_slice(&wallet::u256(denom + bf));
                    return Ok(out);
                }
            }
            self.inner.call(to, data)
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> { self.inner.block(tag) }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> { self.inner.block_by_hash(hash) }
        fn logs(&self, a: &[u8; 20], t: &[u8; 32], f: u64, to: u64) -> Result<Vec<Value>, String> { self.inner.logs(a, t, f, to) }
        fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> { self.inner.code_len(a) }
        fn chain_id(&self) -> Result<u64, String> { self.inner.chain_id() }
    }
    let desk_hex = "0xbAf1F99145D4F09c731273fc78709785dD959880";
    let desk = util::eth_address(desk_hex).unwrap();
    let (mut b, root) = bridge("r17-desk-fee");
    b.cfg.deployment.desk = desk_hex.into();
    b.eth_override = Some(Box::new(DeskReplay { inner: Replay::load(), desk, fail_quote: false, fail_fee_bps: false, fee_bps: 30 }));
    let p = ok(&b.plan_deposit("dUSDC".into(), "100".into()));
    assert_eq!(p["deposit_fees"], "300000", "{p}");
    assert_eq!(p["deposit_fees_text"], "0.3", "{p}");
    assert_eq!(p["total_to_send"], "100300000", "{p}");
    assert_eq!(p["total_to_send_text"], "100.3", "{p}");
    // If quoting fails but feeBps() answers (e.g. 50 bps = 0.5%), the warning reports that fee without hardcoding 0.3%.
    b.eth_override = Some(Box::new(DeskReplay { inner: Replay::load(), desk, fail_quote: true, fail_fee_bps: false, fee_bps: 50 }));
    let p2 = ok(&b.plan_deposit("dUSDC".into(), "100".into()));
    let w2: Vec<&str> = p2["warnings"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(w2.iter().any(|s| s.contains("0.5%") && !s.contains("0.3%")), "{p2}");
    // If both quote() and feeBps() fail, say "the deposit desk's bridge fee" without hardcoding 0.3%.
    b.eth_override = Some(Box::new(DeskReplay { inner: Replay::load(), desk, fail_quote: true, fail_fee_bps: true, fee_bps: 50 }));
    let p3 = ok(&b.plan_deposit("dUSDC".into(), "100".into()));
    let w3: Vec<&str> = p3["warnings"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(w3.iter().any(|s| s.to_ascii_lowercase().contains("the deposit desk's bridge fee") && !s.contains("0.3%")), "{p3}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn custom_sepolia_rpc_does_not_fall_back_to_public_rpcs() {
    assert!(!sepolia_fallbacks(11_155_111, config::DEFAULT_SEPOLIA_RPC).is_empty());
    assert!(sepolia_fallbacks(11_155_111, "http://127.0.0.1:1").is_empty());
    assert!(sepolia_fallbacks(11_155_111, "https://my-own-node.example").is_empty());
    let (mut b, root) = bridge("r12-custom-rpc");
    b.eth_override = None;
    b.cfg.eth_rpc = vec![(11_155_111, "http://127.0.0.1:1".into())];
    let e = b.eth_for(11_155_111).unwrap().chain_id().unwrap_err();
    assert!(e.contains("127.0.0.1:1"), "expected error naming custom RPC, got: {e}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deposits_time_budget_returns_reading_then_finishes_on_next_call() {
    struct SlowNarrow {
        vault: [u8; 20],
        log: Value,
        finalized: u64,
        latest: u64,
        delay: std::sync::Arc<std::sync::Mutex<std::time::Duration>>,
    }
    impl EthSource for SlowNarrow {
        fn describe(&self) -> String { "slow-narrow".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let mut word = vec![0u8; 32];
            if data == eth::calldata("depositCount()", &[]) && *to == self.vault {
                word[31] = 1;
            }
            Ok(word)
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let n = match tag { "latest" => self.latest, "finalized" => self.finalized, _ => self.finalized - 10 };
            Ok(eth::BlockInfo { number: n, hash: format!("0x{}", "11".repeat(32)), timestamp: 1_794_600_000 })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
        fn logs(&self, addr: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
            let d = *self.delay.lock().unwrap();
            if !d.is_zero() {
                std::thread::sleep(d);
            }
            if to - from + 1 > 1400 {
                return Err("https://sepolia.gateway.tenderly.co refused eth_getLogs: invalid params: Block range too large: maximum 1400 blocks without an access key.".into());
            }
            if *addr != self.vault {
                return Ok(vec![]);
            }
            let bn = u64::from_str_radix(self.log["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
            Ok(if (from..=to).contains(&bn) { vec![self.log.clone()] } else { vec![] })
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let v4 = config::builtin("bridge-test-network-v4").unwrap();
    let finalized = v4.vault_create_block + 3_500;
    let latest = finalized + 20;
    let dep_block = v4.vault_create_block + 3_200;
    let comm = [0x77u8; 32];
    let mut data = Vec::new();
    data.extend_from_slice(&wallet::u256(0));
    data.extend_from_slice(&comm);
    data.extend_from_slice(&wallet::u256(0));
    data.extend_from_slice(&util::sha256(&[b"root", &0u64.to_be_bytes()]));
    let log = json!({
        "address": eth::addr_hex(&v4.vault),
        "blockNumber": format!("0x{dep_block:x}"),
        "transactionHash": format!("0x{}", "99".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), format!("0x{}", "00".repeat(32))],
        "data": hex0x(&data),
        "removed": false,
    });
    let delay = std::sync::Arc::new(std::sync::Mutex::new(std::time::Duration::from_millis(20)));
    let (mut b, root) = bridge("l1-budget");
    b.cfg.deployment = config::builtin("bridge-test-network-v5").unwrap();
    b.eth_override = Some(Box::new(SlowNarrow { vault: v4.vault, log, finalized, latest, delay: delay.clone() }));
    b.relayed.log_reader.budget_override = Some(std::time::Duration::from_millis(15));
    let mut stored = store::new_deposit(
        &eth::addr_hex(&[0u8; 20]), "ETH", 0, 10_000_000_000_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "public", &hex0x(&comm), "", "wallet",
    );
    stored["deployment"] = Value::from(v4.name.clone());
    stored["vault"] = Value::from(util::checksum_address(&v4.vault));
    stored["chain_id"] = Value::from(v4.chain_id);
    b.store().put_deposit(stored).unwrap();

    // First call hits the time budget: returns rows with unknown stage + top-level reading progress.
    let first = ok(&b.deposits());
    assert!(first["reading"].is_object(), "expected reading progress: {first}");
    assert_eq!(first["reading"]["scanned"].as_u64(), Some(1400));
    assert_eq!(first["reading"]["total"].as_u64(), Some(latest - v4.vault_create_block + 1));
    assert!(first["reading"]["message"].as_str().unwrap().contains("Reading the vault's deposits:"), "{first}");
    assert_eq!(first["deposits"].as_array().unwrap().len(), 1);
    assert_eq!(first["deposits"][0]["stage"], "unknown");

    // Next call resumes from cache and finishes.
    *delay.lock().unwrap() = std::time::Duration::ZERO;
    b.relayed.log_reader.budget_override = Some(std::time::Duration::from_secs(8));
    let second = ok(&b.deposits());
    assert!(second.get("reading").is_none(), "expected reading cleared: {second}");
    assert_eq!(second["deposits"][0]["stage"], "finalized", "{second}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deposits_one_failing_deployment_and_mismatched_deployment_keep_other_rows_working() {
    struct PartialFail {
        ok_vault: [u8; 20],
        bad_vault: [u8; 20],
        ok_log: Value,
    }
    impl EthSource for PartialFail {
        fn describe(&self) -> String { "partial-fail".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            if *to == self.bad_vault {
                return Err("vault RPC exploded for v2".into());
            }
            let mut word = vec![0u8; 32];
            if data == eth::calldata("depositCount()", &[]) && *to == self.ok_vault {
                word[31] = 1;
            }
            Ok(word)
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let n = match tag { "latest" => 12_200_100, "finalized" => 12_200_000, _ => 12_199_900 };
            Ok(eth::BlockInfo { number: n, hash: format!("0x{}", "11".repeat(32)), timestamp: 1_794_600_000 })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
        fn logs(&self, addr: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
            if *addr == self.bad_vault {
                return Err("vault RPC exploded for v2".into());
            }
            Ok(if *addr == self.ok_vault { vec![self.ok_log.clone()] } else { vec![] })
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(0) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let v5 = config::builtin("bridge-test-network-v5").unwrap();
    let v4 = config::builtin("bridge-test-network-v4").unwrap();
    let v2 = config::builtin("sepolia-demo-v2").unwrap();
    let comm_ok = [0x44u8; 32];
    let mut data = Vec::new();
    data.extend_from_slice(&wallet::u256(0));
    data.extend_from_slice(&comm_ok);
    data.extend_from_slice(&wallet::u256(0));
    data.extend_from_slice(&util::sha256(&[b"root", &0u64.to_be_bytes()]));
    let ok_log = json!({
        "address": eth::addr_hex(&v4.vault),
        "blockNumber": "0xba25bc",
        "transactionHash": format!("0x{}", "77".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), format!("0x{}", "00".repeat(32))],
        "data": hex0x(&data),
        "removed": false,
    });
    let (mut b, root) = bridge("l1-partial-fail");
    b.cfg.deployment = v5;
    b.eth_override = Some(Box::new(PartialFail { ok_vault: v4.vault, bad_vault: v2.vault, ok_log }));

    // Row 1: v2 (RPC fails)
    let mut r_bad = store::new_deposit(&eth::addr_hex(&[0u8; 20]), "ETH", 0, 10_000_000_000_000_000, "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "public", &hex0x(&[0x11; 32]), "", "wallet");
    r_bad["deployment"] = Value::from(v2.name.clone());
    r_bad["vault"] = Value::from(util::checksum_address(&v2.vault));
    r_bad["chain_id"] = Value::from(v2.chain_id);
    b.store().put_deposit(r_bad).unwrap();

    // Row 2: v4 (succeeds)
    let mut r_ok = store::new_deposit(&eth::addr_hex(&[0u8; 20]), "ETH", 0, 10_000_000_000_000_000, "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "public", &hex0x(&comm_ok), "", "wallet");
    r_ok["deployment"] = Value::from(v4.name.clone());
    r_ok["vault"] = Value::from(util::checksum_address(&v4.vault));
    r_ok["chain_id"] = Value::from(v4.chain_id);
    b.store().put_deposit(r_ok).unwrap();

    // Row 3: unknown deployment (must get deposit_deployment's error, not a silent read of v5)
    let mut r_unknown = store::new_deposit(&eth::addr_hex(&[0u8; 20]), "ETH", 0, 10_000_000_000_000_000, "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "public", &hex0x(&[0x22; 32]), "", "wallet");
    r_unknown["deployment"] = Value::from("future-vault-v99");
    b.store().put_deposit(r_unknown).unwrap();

    // Row 4: mismatched vault for v4 (must get deposit_deployment's error)
    let mut r_mismatch = store::new_deposit(&eth::addr_hex(&[0u8; 20]), "ETH", 0, 10_000_000_000_000_000, "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "public", &hex0x(&[0x33; 32]), "", "wallet");
    r_mismatch["deployment"] = Value::from(v4.name.clone());
    r_mismatch["vault"] = Value::from(util::checksum_address(&v2.vault));
    r_mismatch["chain_id"] = Value::from(v4.chain_id);
    b.store().put_deposit(r_mismatch).unwrap();

    let res = ok(&b.deposits());
    let rows = res["deposits"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["stage"], "unknown");
    assert!(rows[0]["error"].as_str().unwrap().contains("vault RPC exploded for v2"), "{}", rows[0]);
    assert_eq!(rows[1]["stage"], "finalized", "{}", rows[1]);
    assert_eq!(rows[1]["deployment"]["id"], v4.name);
    assert_eq!(rows[2]["stage"], "unknown");
    assert!(rows[2]["error"].as_str().unwrap().contains("future-vault-v99"), "{}", rows[2]);
    assert!(rows[2]["deployment"].is_null());
    assert_eq!(rows[3]["stage"], "unknown");
    assert!(rows[3]["error"].as_str().unwrap().contains("stored vault is not the vault"), "{}", rows[3]);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn set_eth_rpc_deletes_vault_log_caches_for_that_chain() {
    let (mut b, root) = bridge("r3-rpc-clear-cache");
    let sep_vault = [0x11u8; 20];
    let other_vault = [0x22u8; 20];
    let sep_cache = eth::vault_cache_path(&b.data, 11_155_111, &sep_vault);
    let other_cache = eth::vault_cache_path(&b.data, 1, &other_vault);
    util::write_private(&sep_cache, b"{\"version\":1}").unwrap();
    util::write_private(&other_cache, b"{\"version\":1}").unwrap();
    b.relayed.log_reader.span_by_chain.insert(11_155_111, 1400);
    b.relayed.log_reader.span_by_chain.insert(1, 500);
    b.relayed.log_reader.tail_by_vault.insert((11_155_111, sep_vault), eth::TailProgress { tail_from: 100, scanned_to: 200, events: vec![] });
    b.relayed.log_reader.tail_by_vault.insert((1, other_vault), eth::TailProgress { tail_from: 10, scanned_to: 20, events: vec![] });
    assert!(sep_cache.exists() && other_cache.exists());

    let res = ok(&b.set_eth_rpc("11155111".into(), "http://127.0.0.1:1".into()));
    assert_eq!(res["chain_id"], 11_155_111);
    assert!(!sep_cache.exists(), "Sepolia cache file must be removed on RPC change");
    assert!(other_cache.exists(), "other chain's cache file must stay");
    assert!(!b.relayed.log_reader.span_by_chain.contains_key(&11_155_111));
    assert_eq!(b.relayed.log_reader.span_by_chain.get(&1), Some(&500));
    assert!(!b.relayed.log_reader.tail_by_vault.contains_key(&(11_155_111, sep_vault)), "Sepolia tail progress must be dropped on RPC change");
    assert!(b.relayed.log_reader.tail_by_vault.contains_key(&(1, other_vault)), "other chain tail progress must stay");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn old_bridge_deposit_claims_no_anchor_numbers_and_names_its_bridge() {
    let v5 = config::builtin("bridge-test-network-v5").unwrap();
    let v2 = config::builtin("sepolia-demo-v2").unwrap(); // attested deployment, NOT active when v5 is active
    let (mut b, root) = bridge("r3-old-bridge-card");
    b.cfg.deployment = v5;
    // Replay serves sepolia-demo-v2's real Deposit logs (including leaf 0: 0xa50e0f44...).
    let mut r_v2 = store::new_deposit(
        &eth::addr_hex(&[0u8; 20]),
        "ETH",
        0,
        10_000_000_000_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "public",
        "0xa50e0f44940eca30735460fa9b657d6ab948fc422b29b1293be0f7e5d6b7ad2e",
        "",
        "wallet",
    );
    r_v2["deployment"] = Value::from(v2.name.clone());
    r_v2["vault"] = Value::from(util::checksum_address(&v2.vault));
    r_v2["chain_id"] = Value::from(v2.chain_id);
    b.store().put_deposit(r_v2).unwrap();

    let res = ok(&b.deposits());
    let row = &res["deposits"][0];
    let serialized = row.to_string();
    assert_eq!(row["stage"], "finalized", "{row}");
    assert_eq!(row["deployment"]["id"], "sepolia-demo-v2");
    assert_eq!(row["deployment"]["current"], false);
    assert!(!serialized.contains("under the anchor"), "must not claim anchor numbers: {row}");
    assert!(!serialized.contains("waits for the next attestation update"), "must not claim attestation wait: {row}");
    assert!(row["anonymity_set"].as_u64().unwrap_or(0) >= 1, "finalized count is non-zero: {row}");
    let anchor_step = row["timeline"].as_array().unwrap().iter().find(|s| s["step"] == "anchored").unwrap();
    let detail = anchor_step["detail"].as_str().unwrap();
    assert!(detail.contains("local demo bridge v2") && !detail.contains("sepolia-demo-v2") && detail.contains("which is closed: ") && !detail.contains("Settings"), "{detail}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn claim_material_and_leaf_index_return_reading_mid_scan_not_error() {
    struct SlowReplay {
        inner: Replay,
        finalized: u64,
        latest: u64,
        delay: std::sync::Arc<std::sync::Mutex<std::time::Duration>>,
    }
    impl EthSource for SlowReplay {
        fn describe(&self) -> String { "slow-replay".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> { self.inner.call(to, data) }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            match tag {
                "finalized" => Ok(eth::BlockInfo { number: self.finalized, hash: format!("0x{}", "11".repeat(32)), timestamp: 1_794_600_000 }),
                "latest" => Ok(eth::BlockInfo { number: self.latest, hash: format!("0x{}", "22".repeat(32)), timestamp: 1_794_600_100 }),
                _ => self.inner.block(tag),
            }
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> { self.inner.block_by_hash(hash) }
        fn logs(&self, addr: &[u8; 20], topic: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
            let d = *self.delay.lock().unwrap();
            if !d.is_zero() {
                std::thread::sleep(d);
            }
            if to - from + 1 > 5 {
                return Err("mock refused eth_getLogs: maximum 5 blocks".into());
            }
            self.inner.logs(addr, topic, from, to)
        }
        fn code_len(&self, addr: &[u8; 20]) -> Result<usize, String> { self.inner.code_len(addr) }
        fn chain_id(&self) -> Result<u64, String> { self.inner.chain_id() }
    }

    let (mut b, root) = bridge("r3-claim-reading");
    let start = b.cfg.deployment.vault_create_block;
    let finalized = start + 500; // replay logs sit around start + 17..start + 21
    let latest = finalized + 4;
    let delay = std::sync::Arc::new(std::sync::Mutex::new(std::time::Duration::from_millis(20)));
    b.eth_override = Some(Box::new(SlowReplay { inner: Replay::load(), finalized, latest, delay: delay.clone() }));
    b.relayed.log_reader.budget_override = Some(std::time::Duration::from_millis(15));
    let mut dep = store::new_deposit(
        &eth::addr_hex(&[0u8; 20]),
        "ETH",
        0,
        10_000_000_000_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        "0xa50e0f44940eca30735460fa9b657d6ab948fc422b29b1293be0f7e5d6b7ad2e",
        &hex0x(&[0x11; 32]),
        "local",
    );
    dep["deployment"] = Value::from(b.cfg.deployment.name.clone());
    let id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep.clone()).unwrap();

    // 1. claim_plan returns a retryable `reading` reply (not an error) when mid-scan.
    let plan = ok(&b.claim_plan(id.clone()));
    assert_eq!(plan["ok"], false, "{plan}");
    assert!(plan["reading"].is_object(), "expected reading progress: {plan}");
    assert!(plan.get("error").is_none() || plan["error"].is_null(), "must not be an error: {plan}");

    // 2. claim_material itself returns ClaimMaterial::Reading(progress), not Err.
    match b.claim_material(&dep).unwrap() {
        ClaimMaterial::Reading(p) => assert!(p.scanned > 0 && p.total > 0, "{p:?}"),
        ClaimMaterial::Ready { .. } => panic!("expected Reading mid-scan"),
    }

    // 3. leaf_index returns Ok(Err(progress)) mid-scan, then Ok(Ok(0)) once finished.
    assert!(b.leaf_index(&dep).unwrap().is_err(), "expected Reading progress from leaf_index");
    *delay.lock().unwrap() = std::time::Duration::ZERO;
    b.relayed.log_reader.budget_override = Some(std::time::Duration::from_secs(8));
    assert_eq!(b.leaf_index(&dep).unwrap().unwrap(), 0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn r53_waiting_for_block_claim_polls_lez_across_inclusion_revert_outage_restart_throttle_and_timeout() {
    use std::sync::{Arc, Mutex};

    struct TxPollRpc {
        url: String,
        tx_reply: Mutex<Result<Value, lez::Problem>>,
        receipt_reply: Mutex<Result<Value, lez::Problem>>,
        tx_calls: Mutex<Vec<String>>,
        receipt_calls: Mutex<Vec<String>>,
    }

    impl TxPollRpc {
        fn new(tag: &str) -> Arc<Self> {
            Arc::new(TxPollRpc {
                url: format!("https://r53-tx-poll-{tag}.test/"),
                tx_reply: Mutex::new(Ok(Value::Null)),
                receipt_reply: Mutex::new(Ok(json!({ "success": true }))),
                tx_calls: Mutex::new(Vec::new()),
                receipt_calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl lez::LezRpc for TxPollRpc {
        fn describe(&self) -> String {
            self.url.clone()
        }
        fn call(&self, method: &str, params: Value) -> Result<Value, lez::Problem> {
            match method {
                "getTransaction" => {
                    self.tx_calls
                        .lock()
                        .unwrap()
                        .push(params[0].as_str().unwrap_or_default().to_owned());
                    self.tx_reply.lock().unwrap().clone()
                }
                "getTransactionReceipt" => {
                    self.receipt_calls
                        .lock()
                        .unwrap()
                        .push(params[0].as_str().unwrap_or_default().to_owned());
                    self.receipt_reply.lock().unwrap().clone()
                }
                other => Err(lez::Problem::new("refused", format!("unexpected {other}"))),
            }
        }
    }

    let tx = "5f0c24d4909c68b28e4bdb620a8ce7039f78ac28fcc2108cb2f27513a2b2bc61";
    let wait_note = "Sent. Logos hasn't put it in a block yet; this app keeps checking, also after you close and reopen it.";
    let timeout_note = "Sent 30 min ago, and no Logos block holds it yet. It can still land, so this app keeps checking. You can also claim this deposit again: only one of the two can count.";

    let write_waiting_job = |data: &std::path::Path, id: &str, sent_at: u64| {
        let dir = jobs::jobs_dir(data);
        util::private_dir(&dir).unwrap();
        let rec = json!({
            "id": id,
            "kind": "claim",
            "subject": "dep-1",
            "state": "running",
            "phase": "confirm",
            "phases": [
                { "phase": "fetch", "at": sent_at.saturating_sub(5_000) },
                { "phase": "submit", "at": sent_at.saturating_sub(1_000) },
                { "phase": "confirm", "at": sent_at }
            ],
            "started": sent_at.saturating_sub(5_000),
            "finished": null,
            "paused_ms": 0,
            "paused_since": null,
            "pid": 999_999,
            "pgid": 999_999,
            "step": 0,
            "steps": 1,
            "dry_run": false,
            "guarded": true,
            "prove_estimate_s": 0,
            "peak_estimate_mb": 0,
            "peak_rss_mb": 0,
            "exit": 1,
            "error": null,
            "result": null,
            "cancel_requested": false,
            "waiting_for_block": true,
            "sent_tx": tx,
            "sent_at": sent_at,
            "note": wait_note,
            "meta": {}
        });
        std::fs::write(dir.join(format!("{id}.json")), rec.to_string()).unwrap();
        std::fs::write(
            dir.join(format!("{id}.log")),
            format!("submitted in 1.2s\ntx {tx}\nError: not included\n\nCaused by:\n    timed out\n"),
        )
        .unwrap();
    };

    // 1. Slow then included (applied receipt) + 10 s throttle (two reads within 10 s make 1 LEZ call).
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (mut b, root) = bridge("r53-slow-included");
        let rpc = TxPollRpc::new("slow-included");
        b.relayed.rpc_override = Some(rpc.clone());
        write_waiting_job(&b.data, "claim-slow", clock.now_ms());

        // First read at t = 0: not found yet (1 LEZ call).
        let j1 = ok(&b.job("claim-slow".into()));
        assert_eq!(j1["state"], "running", "{j1}");
        assert_eq!(j1["phase"], "confirm");
        assert_eq!(j1["waiting_for_block"], true);
        assert_eq!(j1["can_cancel"], false);
        assert_eq!(j1["can_pause"], false);
        assert_eq!(j1["can_resume"], false);
        assert_eq!(j1["note"], wait_note);
        assert_eq!(rpc.tx_calls.lock().unwrap().len(), 1);

        // Second read 5 s later (via job() AND jobs()): still within 10 s -> ZERO extra LEZ calls.
        clock.advance_s(5);
        let j2 = ok(&b.job("claim-slow".into()));
        assert_eq!(j2["state"], "running");
        let list = ok(&b.jobs());
        assert_eq!(list["jobs"][0]["id"], "claim-slow");
        assert_eq!(rpc.tx_calls.lock().unwrap().len(), 1, "two status reads within 10 s must make 1 LEZ call");

        // Advance another 5 s (total 10 s) and include tx in block 5050 with applied receipt.
        clock.advance_s(5);
        *rpc.tx_reply.lock().unwrap() = Ok(json!([{}, 5050]));
        *rpc.receipt_reply.lock().unwrap() = Ok(json!({ "success": true }));

        let j3 = ok(&b.job("claim-slow".into()));
        assert_eq!(j3["state"], "done", "{j3}");
        assert_eq!(j3["phase"], "done");
        assert_eq!(j3["waiting_for_block"], false);
        assert_eq!(j3["result"]["block"], 5050, "{j3}");
        assert_eq!(j3["result"]["tx"], tx, "{j3}");
        assert_eq!(rpc.tx_calls.lock().unwrap().len(), 2);
        assert_eq!(rpc.receipt_calls.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    // 1b. Slow then included when LEZ endpoint does not serve getTransactionReceipt (-32601) -> done.
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (mut b, root) = bridge("r53-no-receipt");
        let rpc = TxPollRpc::new("no-receipt");
        *rpc.tx_reply.lock().unwrap() = Ok(json!([{}, 5051]));
        let mnf = lez::rpc_response_result(
            &rpc.url,
            "getTransactionReceipt",
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}),
        )
        .unwrap_err();
        *rpc.receipt_reply.lock().unwrap() = Err(mnf);
        b.relayed.rpc_override = Some(rpc.clone());
        write_waiting_job(&b.data, "claim-noreceipt", clock.now_ms());

        let list = ok(&b.jobs());
        let j = &list["jobs"][0];
        assert_eq!(j["state"], "done", "{j}");
        assert_eq!(j["result"]["block"], 5051, "{j}");
        let _ = std::fs::remove_dir_all(root);
    }

    // 2. Reverted on chain (getTransactionReceipt returns success: false) -> failed with plain text.
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (mut b, root) = bridge("r53-reverted-chain");
        let rpc = TxPollRpc::new("reverted-chain");
        *rpc.tx_reply.lock().unwrap() = Ok(json!([{}, 5052]));
        *rpc.receipt_reply.lock().unwrap() = Ok(json!({ "success": false }));
        b.relayed.rpc_override = Some(rpc.clone());
        write_waiting_job(&b.data, "claim-rev", clock.now_ms());

        let j = ok(&b.job("claim-rev".into()));
        assert_eq!(j["state"], "failed", "{j}");
        assert_eq!(j["waiting_for_block"], false);
        assert_eq!(j["error"]["code"], "reverted", "{j}");
        let msg = j["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("5052") && msg.to_ascii_lowercase().contains("revert"), "{msg}");
        assert!(!crate::retry::has_raw_error_details(msg), "reverted error must be plain: {msg}");
        let _ = std::fs::remove_dir_all(root);
    }

    // 3. Outage while waiting -> keeps waiting with plain_outage_note, then succeeds once LEZ answers.
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (mut b, root) = bridge("r53-outage");
        let rpc = TxPollRpc::new("outage");
        *rpc.tx_reply.lock().unwrap() = Err(lez::http_transport_problem(&rpc.url, "connection timed out"));
        b.relayed.rpc_override = Some(rpc.clone());
        write_waiting_job(&b.data, "claim-outage", clock.now_ms());

        let j1 = ok(&b.job("claim-outage".into()));
        assert_eq!(j1["state"], "running", "{j1}");
        assert_eq!(j1["waiting_for_block"], true);
        let note = j1["note"].as_str().unwrap_or_default();
        assert_eq!(note, crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, None));
        assert!(!crate::retry::has_raw_error_details(note));

        // 10 s later: LEZ answers with block 5053 and applied receipt -> done!
        clock.advance_s(10);
        *rpc.tx_reply.lock().unwrap() = Ok(json!([{}, 5053]));
        *rpc.receipt_reply.lock().unwrap() = Ok(json!({ "success": true }));
        let j2 = ok(&b.job("claim-outage".into()));
        assert_eq!(j2["state"], "done", "{j2}");
        assert_eq!(j2["result"]["block"], 5053);
        let _ = std::fs::remove_dir_all(root);
    }

    // 4. Module restarted while waiting: new Bridge instance adopts and continues polling until included.
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (b1, root) = bridge("r53-restart");
        write_waiting_job(&b1.data, "claim-restart", clock.now_ms());
        // Also write a second job that crashed unwatched with `tx <64 hex>` + `Error: not included`.
        let jobs_dir = jobs::jobs_dir(&b1.data);
        std::fs::write(
            jobs_dir.join("claim-unwatched.json"),
            json!({
                "id": "claim-unwatched",
                "kind": "claim",
                "subject": "dep-2",
                "state": "running",
                "phase": "submit",
                "phases": [{ "phase": "fetch", "at": clock.now_ms() - 5_000 }],
                "started": clock.now_ms() - 5_000,
                "finished": null,
                "paused_ms": 0,
                "paused_since": null,
                "pid": 999_999,
                "pgid": 999_999,
                "meta": {}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            jobs_dir.join("claim-unwatched.log"),
            format!("submitted in 1.2s\ntx {tx}\nError: not included\n"),
        )
        .unwrap();
        let data = b1.data.clone();
        drop(b1);

        // New Bridge instance (simulating restart) calls adopt().
        let mut b2 = Bridge {
            data,
            cfg: Config::default(),
            fixtures: None,
            registry_cache: None,
            eth_override: Some(Box::new(Replay::load())),
            relayed: Default::default(),
        };
        b2.runner().adopt();
        let rpc = TxPollRpc::new("restart");
        b2.relayed.rpc_override = Some(rpc.clone());

        let j_wait = ok(&b2.job("claim-restart".into()));
        assert_eq!(j_wait["state"], "running", "{j_wait}");
        assert_eq!(j_wait["waiting_for_block"], true);
        assert_eq!(j_wait["can_cancel"], false);

        let j_unw = ok(&b2.job("claim-unwatched".into()));
        assert_eq!(j_unw["state"], "running", "{j_unw}");
        assert_eq!(j_unw["waiting_for_block"], true);
        assert_eq!(j_unw["sent_tx"], tx);

        clock.advance_s(10);
        *rpc.tx_reply.lock().unwrap() = Ok(json!([{}, 5054]));
        let j_done = ok(&b2.job("claim-restart".into()));
        assert_eq!(j_done["state"], "done", "{j_done}");
        assert_eq!(j_done["result"]["block"], 5054);
        let _ = std::fs::remove_dir_all(root);
    }

    // 5. After 30 minutes with tx still not found: said plainly, still waiting, never "failed" (a sent
    //    transaction can land hours later), the wallet free for other jobs, and it can still end well.
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (mut b, root) = bridge("r53-timeout-30m");
        let rpc = TxPollRpc::new("timeout-30m");
        b.relayed.rpc_override = Some(rpc.clone());
        write_waiting_job(&b.data, "claim-30m", clock.now_ms());

        // At 29 min 50 s: still waiting.
        clock.advance_s(29 * 60 + 50);
        let j1 = ok(&b.job("claim-30m".into()));
        assert_eq!(j1["state"], "running", "{j1}");
        assert_eq!(j1["waiting_for_block"], true);

        assert!(b.runner().busy().is_some());
        clock.advance_s(10);
        let j2 = ok(&b.job("claim-30m".into()));
        assert_eq!((j2["state"].as_str(), j2["waiting_for_block"].as_bool(), j2["overdue"].as_bool()), (Some("running"), Some(true), Some(true)), "{j2}");
        assert!(j2["error"].is_null(), "{j2}");
        assert_eq!(j2["sent_tx"], tx, "{j2}");
        assert_eq!(j2["note"], timeout_note, "{j2}");
        assert!(b.runner().busy().is_none(), "an overdue wait doesn't hold the wallet");
        clock.advance_s(3 * 3600);
        *rpc.tx_reply.lock().unwrap() = Ok(json!([{}, 6001]));
        let j3 = ok(&b.job("claim-30m".into()));
        assert_eq!((j3["state"].as_str(), j3["result"]["block"].as_u64()), (Some("done"), Some(6001)), "{j3}");
        let _ = std::fs::remove_dir_all(root);
    }

    // 6. Reverted CLI text stays failed at once without polling LEZ.
    {
        lez::reset_receipt_unsupported();
        let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
        let (mut b, root) = bridge("r53-reverted-cli");
        let rpc = TxPollRpc::new("reverted-cli");
        b.relayed.rpc_override = Some(rpc.clone());
        let dir = jobs::jobs_dir(&b.data);
        util::private_dir(&dir).unwrap();
        std::fs::write(
            dir.join("claim-rev-cli.json"),
            json!({
                "id": "claim-rev-cli",
                "kind": "claim",
                "subject": "dep-9",
                "state": "running",
                "phase": "confirm",
                "phases": [],
                "started": clock.now_ms() - 5_000,
                "paused_ms": 0,
                "pid": 999_999,
                "pgid": 999_999,
                "meta": {}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("claim-rev-cli.log"),
            format!("submitted in 1.2s\ntx {tx}\nError: {tx} was included in block 9 but reverted\n"),
        )
        .unwrap();

        let j = ok(&b.job("claim-rev-cli".into()));
        assert_eq!(j["state"], "failed", "{j}");
        assert_ne!(j["waiting_for_block"], true, "{j}");
        assert!(rpc.tx_calls.lock().unwrap().is_empty(), "reverted CLI log must stay failed without polling Logos");
        let _ = std::fs::remove_dir_all(root);
    }
}
