// SPDX-License-Identifier: MIT OR Apache-2.0
//! RFP-022 U5 ("Randomised claim and release privacy delay") end-to-end unit tests.
//!
//! Covers every requirement of Round 32:
//! 1. `plan_deposit`: replaces fixed `CLAIM_WAIT_S` with per-piece random draws in [1 h, 48 h]
//!    while keeping the `SMALL_SET` warning.
//! 2. CLI claim path (`deposits`, `claim_plan`, `claim`): per-deposit draw persisted across
//!    reloads, enforced before `claim_after`, allowed after `FakeClock` advance, allowed early
//!    only with confirmed `claim_early`, recorded per deposit, privacy indicator reflects state,
//!    no draw value in CLI argv/stdin or job logs/meta.
//! 3. Legacy/existing deposits (already claimable before Round 32, old `deposit_time`, no
//!    `claim_after`): first read draws a future time in `[now + 1h, now + 24h]`, never in the past.
//! 4. Names Wallet private claim path (`names_claim_plan`, `claim`): enforced gate, confirmed
//!    override, per-deposit isolation, round 28 `private_uncertain` & in-flight job not blocked,
//!    no draw value in `propose_private_call` args/summary or `wallet.json`.
//! 5. Relayed public claim path (`receive_status`, `receives`, `relayed_claim_check`,
//!    `relayed_claim_check_deposit`, `relayed_claim`, `relayed_claim_build`, `relayed_claim_submit`):
//!    identical `claim_after` across every screen and across restarts, enforced gate on every
//!    entry point, confirmed override, in-flight job & round 28 uncertain markers not blocked,
//!    round 29 outage preserves `claim_after`, no draw value in `propose_relayed_call`,
//!    `bridge_relayClaim`, or `wallet.json`.
//! 6. Send-back & exit release path (`send_back_status`, `send_back_settle`,
//!    `send_back_release_code`, `exits`, `release`): random delay within 24 h after vault delay
//!    ends, existing exit with past `releasable_at` draws a future time (never past), enforced
//!    gate across settle/release_code/release, confirmed override, in-flight `settle_id` &
//!    already-released exit not blocked, no draw value in `bridge_settle` body or `ReleaseCode`.

use super::*;
use crate::delay::{CLAIM_DELAY_MAX_S, CLAIM_DELAY_MIN_S, CLAIM_DELAY_WHY, RELEASE_DELAY_MAX_S, RELEASE_DELAY_MIN_S, RELEASE_DELAY_WHY};
use crate::eth::EthSource;
use crate::lez::{LezRpc, Problem};
use crate::relayed::{claim_nullifier, claim_nullifier_pre_fix, merkle_path, merkle_root};
use crate::retry::clock::FakeClock;
use crate::sendback::exit_leaf;
use crate::util::{sha256, to_hex};
use crate::wallet::stand_in;
use crate::withdraw::WithdrawTo;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

const V8_FIXTURE: &str = include_str!("../testdata/deployment-v8-fixture.json");

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "lez-bridge-u5-{tag}-{}-{:x}",
        std::process::id(),
        u64::from_le_bytes(util::random32().unwrap()[..8].try_into().unwrap())
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("bad json ({e}): {s}"))
}

fn ok(s: &str) -> Value {
    let v = parse(s);
    assert_eq!(v["success"], true, "expected success, got {v}");
    v["value"].clone()
}

fn err(s: &str) -> String {
    let v = parse(s);
    assert_eq!(v["success"], false, "expected error, got {v}");
    v["error"].as_str().expect("error string").to_owned()
}

fn new_bridge(data: PathBuf) -> Bridge {
    let cfg = Config::load(&data);
    let b = Bridge {
        data,
        cfg,
        fixtures: None,
        registry_cache: None,
        eth_override: None,
        relayed: Default::default(),
    };
    b.runner().adopt();
    b
}

fn bytes_json(b: &[u8]) -> Value {
    Value::from(b.iter().map(|x| json!(x)).collect::<Vec<_>>())
}

/// Checks that neither raw draw values nor formatted UTC ready times, duration texts,
/// field names, or delay explanation text leak into `haystack`.
fn assert_no_delay_leak(haystack: &str, label: &str, pairs: &[(u64, u64)], extra_needles: &[&str]) {
    for &(delay_s, ready_at) in pairs {
        // As a number of its own: five digits also turn up by chance inside a long hex message (1 run in 120).
        for needle in [delay_s.to_string(), ready_at.to_string()] {
            let alone = haystack.match_indices(&needle).any(|(i, _)| {
                let edge = |c: Option<char>| c.is_none_or(|c| !c.is_ascii_alphanumeric());
                edge(haystack[..i].chars().next_back()) && edge(haystack[i + needle.len()..].chars().next())
            });
            assert!(!alone, "{label} leaked {needle:?}: {haystack}");
        }
        // Nor inside a message's bytes.
        for needle in [
            util::to_hex(&ready_at.to_le_bytes()),
            util::to_hex(&ready_at.to_be_bytes()),
            crate::delay::format_utc_time(ready_at),
            util::duration_text(delay_s),
        ] {
            assert!(!haystack.contains(&needle), "{label} leaked {needle:?}: {haystack}");
        }
    }
    for needle in extra_needles {
        assert!(!haystack.contains(needle), "{label} leaked {needle:?}: {haystack}");
    }
}

// ── 1. plan_deposit: random per-piece delay + SMALL_SET preserved ────────────

#[test]
fn u5_plan_deposit_uses_random_delay_and_keeps_small_set() {
    let dir = temp_dir("plan");
    let mut b = new_bridge(dir.clone());
    // Direct plan::deposit_plan with deposits_so_far = 3 (< SMALL_SET = 10) verifies SMALL_SET warning + random draws.
    let d = b.deployment().clone();
    let tok = d.tokens.iter().find(|t| t.symbol == "ETH").unwrap();
    let plan = plan::deposit_plan("ETH", tok.decimals, 5 * tok.denoms[1], &tok.denoms, &[0, 0, 0], &[3, 3, 3], &[0.5; 5]).unwrap();
    let warnings = plan["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").contains("Only 3 deposits")),
        "SMALL_SET warning must remain intact: {plan}"
    );
    let pieces = plan["pieces"].as_array().unwrap();
    assert_eq!(pieces.len(), 5, "{plan}");
    for p in pieces {
        assert!(p["send_after_s"].as_u64().is_some(), "send_after_s");
        assert!(
            p.get("claim_after_s").is_none(),
            "plan_deposit must not invent an unenforced claim_after_s: {p}"
        );
        assert!(
            p["claim_delay_text"].as_str().unwrap_or("").contains("2 days"),
            "claim_delay_text should state the random delay range: {p}"
        );
    }
    let advice = plan["claim_advice"].as_str().unwrap();
    assert!(advice.contains("random time"), "claim_advice should describe random delay: {advice}");
    assert!(!advice.contains("a day after"), "fixed 24h wording must be gone: {advice}");
    // Bridge::plan_deposit likewise emits no unenforced claim_after_s.
    let api_plan = ok(&b.plan_deposit("ETH".into(), "0.5".into()));
    for p in api_plan["pieces"].as_array().unwrap() {
        assert!(p.get("claim_after_s").is_none(), "api plan_deposit must not emit claim_after_s: {p}");
        assert!(p["claim_delay_text"].as_str().is_some());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ── 2 & 3. CLI claim path + legacy existing deposit + no draw leak ───────────

struct U5CliEth {
    logs: Vec<Value>,
    latest: u64,
    finalized: u64,
}

impl EthSource for U5CliEth {
    fn describe(&self) -> String {
        "u5-cli-eth".into()
    }
    fn call(&self, _to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if &data[..4] == &util::selector("depositCount()") {
            Ok(eth::word_u64(self.logs.len() as u64).to_vec())
        } else {
            Ok(vec![0u8; 32])
        }
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let n = if tag == "finalized" { self.finalized } else { self.latest };
        Ok(eth::BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: 1_800_000_000 })
    }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> {
        Ok(None)
    }
    fn logs(&self, _: &[u8; 20], _: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        Ok(self
            .logs
            .iter()
            .filter(|l| {
                let b = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
                b >= from && b <= to
            })
            .cloned()
            .collect())
    }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
        Ok(100)
    }
    fn chain_id(&self) -> Result<u64, String> {
        Ok(11_155_111)
    }
}

fn cli_deposit_log(token: &[u8; 20], c: &[u8; 32], leaf_index: u64, root: &[u8; 32], block: u64) -> Value {
    let mut topic_tok = [0u8; 32];
    topic_tok[12..].copy_from_slice(token);
    let mut data = Vec::new();
    data.extend(eth::word_u64(0));
    data.extend(c);
    data.extend(eth::word_u64(leaf_index));
    data.extend(root);
    json!({
        "topics": [hex0x(&eth::deposit_topic()), hex0x(&topic_tok)],
        "data": hex0x(&data),
        "blockNumber": format!("0x{block:x}"),
        "transactionHash": format!("0x{:064x}", leaf_index + 10)
    })
}

fn setup_cli_claim_world(tag: &str) -> (PathBuf, PathBuf, String, String, Deployment, U5NamesEth, Arc<U5Lez>) {
    let dir = temp_dir(tag);
    let capture = dir.join("cli-capture.txt");
    let cli = dir.join("fake-lez-bridge");
    let wallet_dir = dir.join("wallet");
    std::fs::create_dir_all(&wallet_dir).unwrap();
    std::fs::write(wallet_dir.join("storage.json"), "{}").unwrap();
    let dep = Deployment::from_json(&serde_json::from_str::<Value>(V8_FIXTURE).unwrap()).unwrap();
    let tok = &dep.tokens[1]; // dUSDC
    let denom = tok.denoms[0];
    let claimer = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer_b = util::lez_account(claimer).unwrap();
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();
    let k1 = sha256(&[b"cli-k1", tag.as_bytes()]);
    let k2 = sha256(&[b"cli-k2", tag.as_bytes()]);
    let c1 = attested::commitment(&k1, &claimer_b, &tok.eth_token, denom, &cfg_id);
    let c2 = attested::commitment(&k2, &claimer_b, &tok.eth_token, denom, &cfg_id);
    let l1 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c1);
    let l2 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c2);
    let r1 = merkle_root(&l1, 0, &merkle_path(&[l1], 0));
    let r2 = merkle_root(&l2, 1, &merkle_path(&[l1, l2], 1));
    let slot = attested::deposit_root_slot_key(&r2, 83);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&dep.vault, &slot, 1);

    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0", "number": format!("0x{:x}", 12_200_200u64), "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208", "timestamp": "0x6b2bc4d4", "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)), "nonce": "0x0000000000000000", "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)), "blobGasUsed": "0x0", "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let anchor_hash = util::keccak(&attested::encode_header_rlp(&header_json).unwrap());
    header_json["hash"] = json!(hex0x(&anchor_hash));

    let deposit_logs = vec![
        cli_deposit_log(&tok.eth_token, &c1, 0, &r1, 12_200_100),
        cli_deposit_log(&tok.eth_token, &c2, 1, &r2, 12_200_101),
    ];

    let anchor_hash_hex = hex0x(&anchor_hash);
    let show_json = json!({
        "cfg_id": dep.cfg_id,
        "vault": eth::addr_hex(&dep.vault),
        "tokens": dep.tokens.iter().map(|t| json!({
            "eth_token": eth::addr_hex(&t.eth_token),
            "definition": t.definition,
            "decimals": t.decimals,
            "denoms": t.denoms.iter().map(|x| x.to_string()).collect::<Vec<_>>(),
            "claims": vec![0u64; t.denoms.len()],
            "burns": vec![0u64; t.denoms.len()],
            "claimed_value": "0",
            "burned_value": "0",
            "registered": true,
            "mint_frozen": false,
            "burn_frozen": false
        })).collect::<Vec<_>>(),
        "root_source": { "kind": "attested", "slot": 83 },
        "mint_frozen": false,
        "burn_frozen": false,
        "sponsor_amount": "25000000",
        "float": "100000000"
    }).to_string();
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--sequencer\" ]; then shift 2; fi\n\
         if [ \"$1\" = \"--help\" ]; then echo \"--json --secret-file\"; exit 0; fi\n\
         if [ \"$1\" = \"--json\" ]; then shift; fi\n\
         echo \"ARGV:$*\" >> \"{}\"\n\
         case \"$1\" in\n\
           show)\n\
             printf '%s\\n' '{}'\n\
             exit 0\n\
             ;;\n\
           attest)\n\
             echo '{{\"latest_anchor\":{{\"value\":\"{}\"}},\"anchor_recorded\":true,\"slot\":11858080,\"sync_period\":2064}}'\n\
             exit 0\n\
             ;;\n\
           fetch-material)\n\
             shift\n\
             OUT=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--out\" ]; then OUT=\"$2\"; shift 2; else shift; fi\n\
             done\n\
             mkdir -p \"$OUT\"\n\
             echo '{{\"result\":{{}}}}' > \"$OUT/eth_getProof.json\"\n\
             echo '0x00' > \"$OUT/header.rlp.hex\"\n\
             exit 0\n\
             ;;\n\
           claim|claim-attested)\n\
             STDIN_DATA=$(cat)\n\
             echo \"STDIN:$STDIN_DATA\" >> \"{}\"\n\
             echo 'applied in block 500'\n\
             exit 0\n\
             ;;\n\
           *)\n\
             echo '{{}}'\n\
             exit 0\n\
             ;;\n\
         esac\n",
        capture.display(),
        show_json,
        anchor_hash_hex,
        capture.display()
    );
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();

    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let ap = util::lez_account(&dep.attest_program).unwrap();
    let ai = util::hex32(&dep.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    for b in [0x11u8, 0x22, 0x33, 0x44] { store_bytes.extend_from_slice(&[b; 32]); }
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); store_bytes.push(0);
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());

    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);

    let mut accounts = HashMap::new();
    accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        json!({ "nonce": 0, "data": { "actor_states": { dep.bridge_program.clone(): bytes_json(&encode_v8_config(&dep)), lez::NATIVE: bytes_json(&100_000_000u128.to_le_bytes()) } } }),
    );
    accounts.insert(lez::b58(&lez::attest_store_pda(&ap, &ai)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&store_bytes) } } }));
    accounts.insert(lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&anchor_bytes) } } }));

    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(accounts),
        channel: dep.bridge["lez_chain_id"].as_str().unwrap().trim_start_matches("0x").to_owned(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });

    let mut cfg = Config::load(&dir);
    cfg.wallet = "cli".into();
    cfg.cli = Some(cli.display().to_string());
    cfg.wallet_dir = Some(wallet_dir.display().to_string());
    cfg.save(&dir).unwrap();

    let mut b = new_bridge(dir.clone());
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let mut d1 = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer, "private", &hex0x(&c1), &hex0x(&k1), "cli");
    d1["tx_hash"] = json!(format!("0x{:064x}", 10));
    d1["block"] = json!(12_200_100u64);
    d1["leaf_index"] = json!(0);
    d1["deposit_time"] = json!(1_799_000_000u64);
    d1["deployment"] = json!(dep.name);
    d1["chain_id"] = json!(dep.chain_id);
    d1["vault"] = json!(eth::addr_hex(&dep.vault));
    let id1 = d1["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(d1).unwrap();

    let mut d2 = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer, "private", &hex0x(&c2), &hex0x(&k2), "cli");
    d2["tx_hash"] = json!(format!("0x{:064x}", 11));
    d2["block"] = json!(12_200_101u64);
    d2["leaf_index"] = json!(1);
    // Legacy deposit: deposit_time 30 days in the past, NO claim_after in positions.json!
    d2["deposit_time"] = json!(1_790_000_000u64);
    d2["deployment"] = json!(dep.name);
    d2["chain_id"] = json!(dep.chain_id);
    d2["vault"] = json!(eth::addr_hex(&dep.vault));
    let id2 = d2["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(d2).unwrap();

    let eth = U5NamesEth {
        chain_id: dep.chain_id,
        deposit_logs,
        header_json,
        proof_json,
        latest: 12_200_350,
        finalized: 12_200_300,
    };
    (dir, capture, id1, id2, dep, eth, lez)
}

#[test]
fn u5_cli_claim_gate_persistence_legacy_deposit_and_no_draw_leak() {
    let start_s = 1_800_000_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let (dir, capture, id_early, id_wait, _dep, eth, cli_lez) = setup_cli_claim_world("cli-gate");

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5NamesEth {
        chain_id: eth.chain_id,
        deposit_logs: eth.deposit_logs.clone(),
        header_json: eth.header_json.clone(),
        proof_json: eth.proof_json.clone(),
        latest: eth.latest,
        finalized: eth.finalized,
    }));
    b.relayed.rpc_override = Some(cli_lez.clone());
    // First read via deposits(): both deposits get random draws strictly in [start_s + 1h, start_s + 24h].
    let list = ok(&b.deposits());
    let row_e = list["deposits"].as_array().unwrap().iter().find(|r| r["id"] == id_early).unwrap();
    let row_w = list["deposits"].as_array().unwrap().iter().find(|r| r["id"] == id_wait).unwrap();
    let after_e = row_e["claim_after"].as_u64().expect("claim_after drawn");
    let after_w = row_w["claim_after"].as_u64().expect("legacy deposit claim_after drawn");
    assert!((start_s + CLAIM_DELAY_MIN_S..=start_s + CLAIM_DELAY_MAX_S).contains(&after_e), "after_e={after_e}");
    assert!((start_s + CLAIM_DELAY_MIN_S..=start_s + CLAIM_DELAY_MAX_S).contains(&after_w), "legacy deposit must get future draw, got {after_w}");
    assert_eq!(row_w["claim_delay"]["waiting"], true);
    assert_eq!(row_w["claim_delay"]["why"], CLAIM_DELAY_WHY);

    // Persisted raw draw values (must NEVER appear in CLI argv/stdin or job files).
    let raw_e = b.store().deposit(&id_early).unwrap();
    let raw_w = b.store().deposit(&id_wait).unwrap();
    let delay_e = raw_e["claim_delay_s"].as_u64().unwrap();
    let delay_w = raw_w["claim_delay_s"].as_u64().unwrap();
    assert_eq!(after_e, start_s + delay_e);
    assert_eq!(after_w, start_s + delay_w);

    // Reload Bridge after clock advances 5 minutes: exact same claim_after, never re-drawn.
    drop(b);
    clock.advance_s(300);
    let mut b2 = new_bridge(dir.clone());
    b2.eth_override = Some(Box::new(eth));
    b2.relayed.rpc_override = Some(cli_lez.clone());
    let plan_e = ok(&b2.claim_plan(id_early.clone()));
    let plan_w = ok(&b2.claim_plan(id_wait.clone()));
    assert_eq!(plan_e["claim_after"], after_e, "must persist across reload");
    assert_eq!(plan_w["claim_after"], after_w, "legacy deposit must persist across reload");
    assert_eq!(plan_e["claim_early"], true);
    assert_eq!(plan_e["privacy"]["privacy_delay"]["status"], "on");
    assert_eq!(plan_e["privacy"]["privacy_delay"]["active"], true);
    assert_eq!(plan_e["privacy"]["level"], "private");

    // Gate (real CLI send path): refused before ready time with {} and with unconfirmed claim_early.
    let e1 = b2.claim_with_mode(&id_early, &json!({}), false, None).unwrap_err();
    assert!(e1.contains("random privacy delay") && e1.contains(CLAIM_DELAY_WHY) && e1.contains("Nothing was sent"), "{e1}");
    let e2 = b2.claim_with_mode(&id_early, &json!({ "claim_early": true }), false, None).unwrap_err();
    assert!(e2.contains("confirm_weaker"), "{e2}");
    assert!(
        !std::fs::read_to_string(&capture).unwrap_or_default().contains("ARGV:claim-attested"),
        "CLI claim must NOT have been invoked when refused"
    );

    // Legacy deposit is also refused without override (never instant!).
    let e_leg = b2.claim_with_mode(&id_wait, &json!({}), false, None).unwrap_err();
    assert!(e_leg.contains("random privacy delay"), "{e_leg}");

    // Confirmed claim_early on id_early: allowed, recorded ONLY on id_early, indicator flips to overridden.
    let job_e = b2.claim_with_mode(&id_early, &json!({ "claim_early": true, "confirm_weaker": true }), false, None).unwrap();
    let jid_e = job_e["id"].as_str().unwrap().to_owned();
    assert_eq!(b2.store().deposit(&id_early).unwrap()["claim_early"], true);
    assert!(b2.store().deposit(&id_wait).unwrap()["claim_early"].is_null(), "override must be per-deposit");
    let plan_e_after = ok(&b2.claim_plan(id_early.clone()));
    assert_eq!(plan_e_after["privacy"]["privacy_delay"]["status"], "overridden");
    assert_eq!(plan_e_after["privacy"]["privacy_delay"]["active"], false);
    assert_eq!(plan_e_after["privacy"]["level"], "reduced");

    // Wait for job_e to finish so the single-job runner is free for id_wait.
    for _ in 0..40 {
        if ok(&b2.job(jid_e.clone()))["state"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // id_wait is STILL blocked before its claim_after!
    let e_still = b2.claim_with_mode(&id_wait, &json!({}), false, None).unwrap_err();
    assert!(e_still.contains("random privacy delay"), "{e_still}");

    // Advance FakeClock past id_wait's claim_after: allowed WITHOUT claim_early!
    let now_s = crate::delay::now_s();
    clock.advance_s(after_w.saturating_sub(now_s) + 1);
    let job_w = b2.claim_with_mode(&id_wait, &json!({}), false, None).unwrap();
    let jid_w = job_w["id"].as_str().unwrap().to_owned();
    assert!(b2.store().deposit(&id_wait).unwrap()["claim_early"].is_null(), "waiting full delay must not record override");

    // Wait briefly for the tiny fake CLI shell script to finish both jobs.
    for _ in 0..40 {
        let je = ok(&b2.job(jid_e.clone()));
        let jw = ok(&b2.job(jid_w.clone()));
        if je["state"] != "running" && jw["state"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // No draw values (raw OR formatted UTC time / duration text) in CLI argv/stdin or any job JSON/log files!
    let cli_out = std::fs::read_to_string(&capture).unwrap_or_default();
    assert_no_delay_leak(
        &cli_out,
        "CLI output",
        &[(delay_e, after_e), (delay_w, after_w)],
        &["claim_delay_s", "claim_after", CLAIM_DELAY_WHY],
    );
    let jdir = jobs::jobs_dir(&dir);
    for entry in std::fs::read_dir(&jdir).unwrap() {
        let p = entry.unwrap().path();
        let body = std::fs::read_to_string(&p).unwrap_or_default();
        assert_no_delay_leak(
            &body,
            &format!("job file {}", p.display()),
            &[(delay_e, after_e), (delay_w, after_w)],
            &["claim_delay_s", "claim_after", CLAIM_DELAY_WHY],
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ── 4. Names Wallet private claim path ───────────────────────────────────────

struct U5NamesEth {
    chain_id: u64,
    deposit_logs: Vec<Value>,
    header_json: Value,
    proof_json: Value,
    latest: u64,
    finalized: u64,
}

impl EthSource for U5NamesEth {
    fn describe(&self) -> String { "u5-names-eth".into() }
    fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if &data[..4] == &util::selector("depositCount()") {
            Ok(eth::word_u64(self.deposit_logs.len() as u64).to_vec())
        } else {
            Ok(vec![0u8; 32])
        }
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let n = if tag == "finalized" { self.finalized } else { self.latest };
        Ok(eth::BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: 1_800_000_000 })
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        if self.header_json["hash"].as_str().is_some_and(|h| h.eq_ignore_ascii_case(hash)) {
            let n = u64::from_str_radix(self.header_json["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap();
            return Ok(Some(eth::BlockInfo { number: n, hash: hash.to_owned(), timestamp: 1_800_000_000 }));
        }
        Ok(None)
    }
    fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> { Ok(self.deposit_logs.clone()) }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
    fn chain_id(&self) -> Result<u64, String> { Ok(self.chain_id) }
    fn block_json_by_hash(&self, _: &str) -> Result<Option<Value>, String> { Ok(Some(self.header_json.clone())) }
    fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> { Ok(self.proof_json.clone()) }
}

struct U5Lez {
    accounts: Mutex<HashMap<String, Value>>,
    channel: String,
    calls: Mutex<Vec<(String, Value)>>,
    relay_replies: Mutex<Vec<Value>>,
    settle_replies: Mutex<Vec<Value>>,
}

impl LezRpc for U5Lez {
    fn describe(&self) -> String { "u5-lez".into() }
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        self.calls.lock().unwrap().push((method.to_owned(), params.clone()));
        match method {
            "getAccount" => {
                let id = params[0].as_str().unwrap();
                let prog = lez::system_program_id(b"sequencer_stake");
                let stake_pda = lez::b58(&lez::pda(&prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
                if id == stake_pda {
                    let ch = util::hex32(&format!("0x{}", self.channel.trim_start_matches("0x"))).unwrap();
                    let mut raw = vec![0u8, 1u8];
                    raw.extend_from_slice(&ch);
                    return Ok(json!({ "data": { "actor_states": { lez::b58(&prog): raw } } }));
                }
                Ok(self.accounts.lock().unwrap().get(id).cloned().unwrap_or(Value::Null))
            }
            "getChannelId" => Ok(json!(self.channel)),
            "getFeeState" => Ok(json!({ "base_fee_exec": 8, "base_fee_stor": 1 })),
            "getAccountsNonces" => {
                let n = params[0].as_array().map_or(1, Vec::len);
                Ok(Value::from(vec![json!(0); n]))
            }
            "bridge_relayInfo" => Ok(json!({ "payer": "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT", "bridge": "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7", "max_gas": 250000, "max_fee": "2500000", "burns": true })),
            "bridge_relayClaim" => {
                let mut q = self.relay_replies.lock().unwrap();
                Ok(if q.is_empty() { json!({ "ok": true, "tx_hash": "cd".repeat(32) }) } else { q.remove(0) })
            }
            "bridge_settleInfo" => Ok(crate::tests_sendback::payout_info(true, &[0; 32])),
            "bridge_settle" => {
                let mut q = self.settle_replies.lock().unwrap();
                Ok(if q.is_empty() { json!({ "ok": true, "id": "settle-u5-1", "stage": "queued" }) } else { q.remove(0) })
            }
            "bridge_settleStatus" => Ok(json!({ "ok": true, "stage": "queued" })),
            _ => Err(Problem::new("refused", format!("unhandled: {method}"))),
        }
    }
}

fn encode_v8_config(d: &Deployment) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    b.extend(util::hex32(d.bridge["lez_chain_id"].as_str().unwrap()).unwrap());
    b.extend([0u8; 32]);
    b.extend(util::lez_account(&d.token_program).unwrap());
    b.extend([7u8; 32]);
    b.push(0);
    b.extend([7u8; 32]);
    b.extend([7u8; 32]);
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
    b.push(1); // Attested (RFP-021)
    b.extend(util::lez_account(&d.attest_program).unwrap());
    b.extend(util::hex32(&d.attest_instance).unwrap());
    b.extend(83u64.to_le_bytes());
    b.extend(25_000_000u128.to_le_bytes());
    b
}

#[test]
fn u5_names_private_claim_gate_in_flight_uncertain_and_no_draw_leak() {
    stand_in::reset();
    let start_s = 1_800_100_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("names-priv");
    let dep = Deployment::from_json(&serde_json::from_str::<Value>(V8_FIXTURE).unwrap()).unwrap();
    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let tok = &dep.tokens[1]; // dUSDC
    let denom = tok.denoms[0];
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();

    let s1 = sha256(&[b"u5-priv-1"]);
    let s2 = sha256(&[b"u5-priv-2"]);
    let c1 = attested::commitment(&s1, &claimer, &tok.eth_token, denom, &cfg_id);
    let c2 = attested::commitment(&s2, &claimer, &tok.eth_token, denom, &cfg_id);
    let l1 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c1);
    let l2 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c2);
    let r1 = merkle_root(&l1, 0, &merkle_path(&[l1], 0));
    let r2 = merkle_root(&l2, 1, &merkle_path(&[l1, l2], 1));
    let slot = attested::deposit_root_slot_key(&r2, 83);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&dep.vault, &slot, 1);

    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0", "number": format!("0x{:x}", 12_200_200u64), "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208", "timestamp": "0x6b2bc4d4", "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)), "nonce": "0x0000000000000000", "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)), "blobGasUsed": "0x0", "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let anchor_hash = util::keccak(&attested::encode_header_rlp(&header_json).unwrap());
    header_json["hash"] = json!(hex0x(&anchor_hash));

    let deposit_logs = vec![
        cli_deposit_log(&tok.eth_token, &c1, 0, &r1, 12_200_100),
        cli_deposit_log(&tok.eth_token, &c2, 1, &r2, 12_200_101),
    ];

    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let ap = util::lez_account(&dep.attest_program).unwrap();
    let ai = util::hex32(&dep.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    for b in [0x11u8, 0x22, 0x33, 0x44] { store_bytes.extend_from_slice(&[b; 32]); }
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); store_bytes.push(0);
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());

    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);

    let mut accounts = HashMap::new();
    accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        json!({ "nonce": 0, "data": { "actor_states": { dep.bridge_program.clone(): bytes_json(&encode_v8_config(&dep)), lez::NATIVE: bytes_json(&100_000_000u128.to_le_bytes()) } } }),
    );
    accounts.insert(lez::b58(&lez::attest_store_pda(&ap, &ai)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&store_bytes) } } }));
    accounts.insert(lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&anchor_bytes) } } }));

    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(accounts),
        channel: dep.bridge["lez_chain_id"].as_str().unwrap().trim_start_matches("0x").to_owned(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });

    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer_str}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));
    stand_in::answer("propose_private_call", json!({ "request": "req-u5-1", "state": "pending", "check": "ready" }));
    stand_in::answer("request_status", json!({ "request": "req-u5-1", "state": "running", "phase": "prove" }));

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5NamesEth { chain_id: dep.chain_id, deposit_logs: deposit_logs.clone(), header_json: header_json.clone(), proof_json: proof_json.clone(), latest: 12_200_350, finalized: 12_200_300 }));
    b.relayed.rpc_override = Some(lez.clone());
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));

    let mut row1 = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer_str, "private", &hex0x(&c1), &hex0x(&s1), "imported");
    row1["chain_id"] = json!(dep.chain_id); row1["vault"] = json!(eth::addr_hex(&dep.vault)); row1["deployment"] = json!(dep.name);
    let id1 = row1["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(row1).unwrap();

    let mut row2 = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer_str, "private", &hex0x(&c2), &hex0x(&s2), "imported");
    row2["chain_id"] = json!(dep.chain_id); row2["vault"] = json!(eth::addr_hex(&dep.vault)); row2["deployment"] = json!(dep.name);
    let id2 = row2["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(row2).unwrap();

    // names_claim_plan draws & persists claim_after, shows privacy delay ON.
    let plan1 = ok(&b.claim_plan(id1.clone()));
    let after1 = plan1["claim_after"].as_u64().expect("claim_after");
    assert!((start_s + CLAIM_DELAY_MIN_S..=start_s + CLAIM_DELAY_MAX_S).contains(&after1));
    assert_eq!(plan1["claim_early"], true);
    assert_eq!(plan1["privacy"]["privacy_delay"]["status"], "on");
    let delay1 = b.store().deposit(&id1).unwrap()["claim_delay_s"].as_u64().unwrap();

    // Before ready time: refused with {} and with unconfirmed claim_early.
    let e_wait = err(&b.claim(id1.clone(), "{}".into()));
    assert!(e_wait.contains("random privacy delay"), "{e_wait}");
    let e_unconf = err(&b.claim(id1.clone(), json!({ "claim_early": true }).to_string()));
    assert!(e_unconf.contains("confirm_weaker"), "{e_unconf}");
    assert_eq!(stand_in::count("propose_private_call"), 0);

    // Round 28 private_uncertain marker is NOT blocked by the delay: returns uncertain message directly!
    let mut wst = b.wstate().unwrap();
    wst["private_uncertain"] = json!({ format!("claim:{id2}"): crate::retry::clock::now_ms() });
    b.put_wstate(&wst).unwrap();
    let e_unc = err(&b.claim(id2.clone(), "{}".into()));
    assert!(e_unc.contains("doesn't propose it again"), "round 28 uncertain marker must not be masked by delay: {e_unc}");
    // Clear marker on id2.
    let mut wst = b.wstate().unwrap();
    wst["private_uncertain"] = json!({});
    b.put_wstate(&wst).unwrap();

    // Confirmed claim_early on id1: proposes private call, records override, indicator shows overridden.
    let job1 = ok(&b.claim(id1.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(job1["state"], "running");
    assert_eq!(stand_in::count("propose_private_call"), 1);
    assert_eq!(b.store().deposit(&id1).unwrap()["claim_early"], true);
    let plan1_after = ok(&b.claim_plan(id1.clone()));
    assert_eq!(plan1_after["privacy"]["privacy_delay"]["status"], "overridden");

    // In-flight running wallet job is NOT blocked by delay even if claim_early flag were cleared:
    let mut d1_tmp = b.store().deposit(&id1).unwrap();
    d1_tmp["claim_early"] = Value::Null;
    b.store().put_deposit(d1_tmp).unwrap();
    let again = ok(&b.claim(id1.clone(), "{}".into()));
    assert_eq!(again["id"], job1["id"], "in-flight wallet job must return directly without delay block");
    assert_eq!(stand_in::count("propose_private_call"), 1);

    // id2: advance FakeClock past id2's claim_after -> succeeds with {} without override!
    let plan2 = ok(&b.claim_plan(id2.clone()));
    let after2 = plan2["claim_after"].as_u64().unwrap();
    let delay2 = b.store().deposit(&id2).unwrap()["claim_delay_s"].as_u64().unwrap();
    clock.advance_s(after2.saturating_sub(crate::delay::now_s()) + 1);
    stand_in::answer("propose_private_call", json!({ "request": "req-u5-2", "state": "pending", "check": "ready" }));
    let job2 = ok(&b.claim(id2.clone(), "{}".into()));
    assert_eq!(job2["state"], "running");
    assert!(b.store().deposit(&id2).unwrap()["claim_early"].is_null());

    // No draw value (raw OR formatted UTC time / duration text) in propose_private_call args/summary or wallet.json!
    let proposed: String = stand_in::asked()
        .into_iter()
        .filter(|(m, _)| m == "propose_private_call")
        .map(|(_, a)| a.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let wallet_json = std::fs::read_to_string(dir.join("wallet.json")).unwrap_or_default();
    assert_no_delay_leak(
        &proposed,
        "propose_private_call",
        &[(delay1, after1), (delay2, after2)],
        &["claim_delay_s", "claim_after", CLAIM_DELAY_WHY],
    );
    assert_no_delay_leak(
        &wallet_json,
        "wallet.json",
        &[(delay1, after1), (delay2, after2)],
        &["claim_delay_s", "claim_after", CLAIM_DELAY_WHY],
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ── 5. Relayed public claim path ─────────────────────────────────────────────

fn relayed_config_bytes(d: &config::Deployment) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    b.extend([0u8; 32]);
    b.extend([0u8; 32]);
    b.extend(util::lez_account("3gF78HRJNCfabkWFiszahVVacq181aU8SSGua8Cj9ZE4").unwrap());
    b.extend([7u8; 32]);
    b.push(0);
    b.extend([7u8; 32]);
    b.extend([7u8; 32]);
    b.extend([0u8, 0u8]);
    b.extend(1u32.to_le_bytes());
    b.extend([0u8; 20]);
    b.extend(util::lez_account("AuyvsTwpPsbfisc8DCHkhpWLwQg7iG13n4VNBsf3UAwJ").unwrap());
    b.push(18);
    b.extend(3u32.to_le_bytes());
    for dm in [10u128.pow(16), 10u128.pow(17), 10u128.pow(18)] {
        b.extend(dm.to_le_bytes());
    }
    for _ in 0..2 {
        b.extend(3u32.to_le_bytes());
        b.extend([0u8; 24]);
    }
    b.extend([0u8; 32]);
    b.extend([1, 0, 0]);
    b.push(0);
    b.extend(25_000_000u128.to_le_bytes());
    b
}

struct FailingEth;
impl EthSource for FailingEth {
    fn describe(&self) -> String { "down-eth".into() }
    fn call(&self, _: &[u8; 20], _: &[u8]) -> Result<Vec<u8>, String> { Err("timed out".into()) }
    fn block(&self, _: &str) -> Result<eth::BlockInfo, String> { Err("timed out".into()) }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Err("timed out".into()) }
    fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> { Err("timed out".into()) }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Err("timed out".into()) }
    fn chain_id(&self) -> Result<u64, String> { Err("timed out".into()) }
}

#[test]
fn u5_relayed_claim_same_time_every_screen_gate_outage_and_no_draw_leak() {
    stand_in::reset();
    let start_s = 1_800_200_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("relayed-u5");
    let d = config::builtin("bridge-test-network").unwrap();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let bridge_str = "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7";
    let tp_str = "3gF78HRJNCfabkWFiszahVVacq181aU8SSGua8Cj9ZE4";
    let bridge_b = util::lez_account(bridge_str).unwrap();

    let claimer_b = sha256(&[b"u5-rel-claimer"]);
    let claimer = lez::b58(&claimer_b);
    let k1 = sha256(&[b"u5-rel-k1"]);
    let k2 = sha256(&[b"u5-rel-k2"]);
    let c1 = wallet::deposit_commitment(&k1, &claimer_b, &[0; 20], 10u128.pow(16), &cfg_id);
    let c2 = wallet::deposit_commitment(&k2, &claimer_b, &[0; 20], 10u128.pow(16), &cfg_id);
    let l1 = store::deposit_leaf(&cfg_id, &[0; 20], 10u128.pow(16), &c1);
    let l2 = store::deposit_leaf(&cfg_id, &[0; 20], 10u128.pow(16), &c2);
    let r1 = merkle_root(&l1, 0, &merkle_path(&[l1], 0));
    let r2 = merkle_root(&l2, 1, &merkle_path(&[l1, l2], 1));
    let base = 12_200_000u64;
    let logs = vec![
        cli_deposit_log(&[0; 20], &c1, 0, &r1, base + 100),
        cli_deposit_log(&[0; 20], &c2, 1, &r2, base + 101),
    ];

    let mut accounts = HashMap::new();
    accounts.insert(lez::b58(&lez::pda(&bridge_b, &lez::CONFIG_SEED)), json!({ "nonce": 0, "data": { "actor_states": { bridge_str: bytes_json(&relayed_config_bytes(&d)) } } }));
    accounts.insert(lez::b58(&lez::pda(&bridge_b, &lez::root_seed(&r2))), json!({ "nonce": 0, "data": { "actor_states": { bridge_str: [1] } } }));
    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(accounts),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![json!({ "ok": true, "tx_hash": "cd".repeat(32) })]),
        settle_replies: Mutex::new(vec![]),
    });

    let make_file = |k: &[u8; 32], c: &[u8; 32], leaf_idx: u64, block: u64| {
        json!({
            "format": "logos-bridge-claim", "version": 1, "warning": "…", "network": "Sepolia", "chainId": "11155111",
            "vault": "0x8c8b2664de28e5287158db4db65d448638871b74", "cfgId": d.cfg_id,
            "token": { "address": "0x0000000000000000000000000000000000000000", "symbol": "ETH", "decimals": 18 },
            "denominationIndex": 0, "amount": "10000000000000000", "amountText": "0.01 ETH",
            "logosAccount": format!("Public/{claimer}"), "claimKey": hex0x(k), "commitment": hex0x(c),
            "createdAt": "2026-11-14T00:00:00Z",
            "deposit": { "tx": format!("0x{:064x}", leaf_idx + 10), "block": block.to_string(), "leafIndex": leaf_idx.to_string() },
        })
        .to_string()
    };
    let file1 = make_file(&k1, &c1, 0, base + 100);
    let file2 = make_file(&k2, &c2, 1, base + 101);

    let mut cfg = Config::load(&dir);
    cfg.deployment = d.clone();
    cfg.save(&dir).unwrap();

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5CliEth { logs: logs.clone(), latest: base + 250, finalized: base + 200 }));
    b.relayed.rpc_override = Some(lez.clone());

    let store_recv = |b: &Bridge, k: &[u8; 32], c: &[u8; 32], key_idx: u64| -> String {
        let mut row = store::new_deposit(&eth::addr_hex(&[0; 20]), "ETH", 0, 10u128.pow(16), &claimer, "public", &hex0x(c), "", "wallet");
        let o = row.as_object_mut().unwrap();
        o.remove("secret");
        o.insert("key_index".into(), json!(key_idx));
        o.insert("derivation".into(), json!("names-app"));
        o.insert("nullifier".into(), json!(hex0x(&claim_nullifier(k, &claimer_b, &[0; 20], 10u128.pow(16)))));
        o.insert("nullifier_pre_fix".into(), json!(hex0x(&claim_nullifier_pre_fix(k))));
        o.insert("deployment".into(), json!(d.name));
        o.insert("chain_id".into(), json!(d.chain_id));
        o.insert("vault".into(), json!(eth::addr_hex(&d.vault)));
        b.store().put_deposit(row).unwrap();
        store::deposit_id(&hex0x(c))
    };
    let dep1 = store_recv(&b, &k1, &c1, 0);
    let dep2 = store_recv(&b, &k2, &c2, 1);

    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{claimer}"), "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374" } }));
    let k1_hex = to_hex(&k1);
    stand_in::answer("app_secret", json!({
        "granted": true,
        "account": format!("Public/{claimer}"),
        "scope": "RFP022/deposit",
        "tag": "RFP022/ck",
        "first": 0,
        "values": [k1_hex]
    }));

    // Every screen must show the EXACT SAME drawn claim_after (and survive restart).
    let st1 = b.receive_status_now(&dep1).unwrap();
    let after1 = st1["claim_after"].as_u64().expect("receive_status claim_after");
    assert!((start_s + CLAIM_DELAY_MIN_S..=start_s + CLAIM_DELAY_MAX_S).contains(&after1));
    assert!(st1["text"].as_str().unwrap().contains(CLAIM_DELAY_WHY));
    let delay1 = b.store().deposit(&dep1).unwrap()["claim_delay_s"].as_u64().unwrap();

    let rec_list = b.receives_now().unwrap();
    let rec_row = rec_list["receives"].as_array().unwrap().iter().find(|r| r["id"] == dep1).unwrap();
    assert_eq!(rec_row["claim_after"], after1);

    let chk1 = b.relayed_check_now(&file1);
    assert_eq!(chk1["claim_after"], after1);
    assert_eq!(chk1["claim_early"], true);
    assert_eq!(chk1["privacy_report"]["privacy_delay"]["status"], "on");
    let cid1 = chk1["id"].as_str().unwrap().to_owned();

    let chk_dep1 = b.relayed_check_deposit_now(&dep1, &json!({ "wallet_hint": false }));
    assert_eq!(chk_dep1["claim_after"], after1);

    // Reload Bridge: still identical claim_after, and Round 29 outage preserves it too!
    drop(b);
    let mut b_down = new_bridge(dir.clone());
    b_down.eth_override = Some(Box::new(FailingEth));
    b_down.relayed.rpc_override = Some(lez.clone());
    let outage = b_down.receive_status_now(&dep1).unwrap();
    assert_eq!(outage["busy"], true, "{outage}");
    assert!(outage["note"].as_str().unwrap_or("").contains("not answering"), "{outage}");
    assert_eq!(outage["claim_after"], after1, "outage view must preserve drawn claim_after");
    drop(b_down);

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5CliEth { logs: logs.clone(), latest: base + 250, finalized: base + 200 }));
    b.relayed.rpc_override = Some(lez.clone());
    let chk1_re = b.relayed_check_now(&file1);
    assert_eq!(chk1_re["claim_after"], after1, "must survive restart unchanged");

    // Pre-approve program declaration in wallet.json.
    let mut wst = b.wstate().unwrap();
    wst["relay_declared"] = json!({ "programs": [bridge_str, tp_str], "request": "decl-1" });
    b.put_wstate(&wst).unwrap();
    stand_in::answer("request_status", json!({ "state": "approved" }));
    stand_in::answer("propose_relayed_call", json!({ "request": "rel-u5-1", "state": "pending" }));

    // Gate enforced on relayed_claim_now, relayed_build_now, relayed_submit_now!
    assert!(b.relayed_claim_now(&cid1, &json!({})).unwrap_err().contains("random privacy delay"));
    assert!(b.relayed_claim_now(&cid1, &json!({ "claim_early": true })).unwrap_err().contains("confirm_weaker"));
    assert!(b.relayed_build_now(&cid1).unwrap_err().contains("random privacy delay"));
    assert!(b.relayed_submit_now(&cid1, "aa11").unwrap_err().contains("random privacy delay"));
    assert_eq!(stand_in::count("propose_relayed_call"), 0);

    // Confirmed claim_early on dep1: succeeds, records override, indicator updates, build/submit allowed.
    let job1 = b.relayed_claim_now(&cid1, &json!({ "claim_early": true, "confirm_weaker": true })).unwrap();
    assert_eq!(job1["phase"], "approve", "{job1}");
    assert_eq!(b.store().deposit(&dep1).unwrap()["claim_early"], true);
    let chk1_over = b.relayed_check_now(&file1);
    assert_eq!(chk1_over["privacy_report"]["privacy_delay"]["status"], "overridden");

    // Already-running relayed job is NOT blocked by delay even if claim_early is absent:
    let mut d1_tmp = b.store().deposit(&dep1).unwrap();
    d1_tmp["claim_early"] = Value::Null;
    b.store().put_deposit(d1_tmp).unwrap();
    stand_in::answer("request_status", json!({ "state": "pending" }));
    let running = b.relayed_claim_now(&cid1, &json!({})).unwrap();
    assert_eq!(running["id"], job1["id"]);

    // dep2: Round 28 uncertain marker NOT blocked by delay, then advancing FakeClock allows build/submit without override!
    let chk2 = b.relayed_check_now(&file2);
    let cid2 = chk2["id"].as_str().unwrap().to_owned();
    let after2 = chk2["claim_after"].as_u64().unwrap();
    let delay2 = b.store().deposit(&dep2).unwrap()["claim_delay_s"].as_u64().unwrap();
    let mut wst = b.wstate().unwrap();
    wst["relay_uncertain"] = json!({ format!("propose:{cid2}"): crate::retry::clock::now_ms() });
    b.put_wstate(&wst).unwrap();
    let unc = b.relayed_claim_now(&cid2, &json!({})).unwrap();
    assert_eq!(unc["needs"], "uncertain", "round 28 relay_uncertain must not be masked by delay: {unc}");

    clock.advance_s(after2.saturating_sub(crate::delay::now_s()) + 1);
    assert!(b.relayed_build_now(&cid2).is_ok());
    let sub2 = b.relayed_submit_now(&cid2, "0xaa11").unwrap();
    assert_eq!(sub2["phase"], "confirm", "{sub2}");

    // No draw values (raw OR formatted UTC time / duration text) in propose_relayed_call, bridge_relayClaim, or wallet.json!
    let proposed: String = stand_in::asked()
        .into_iter()
        .filter(|(m, _)| m == "propose_relayed_call")
        .map(|(_, a)| a.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let relay_calls: String = lez
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "bridge_relayClaim")
        .map(|(_, p)| p.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let wallet_json = std::fs::read_to_string(dir.join("wallet.json")).unwrap_or_default();
    for (label, text) in [
        ("propose_relayed_call", proposed.as_str()),
        ("bridge_relayClaim", relay_calls.as_str()),
        ("wallet.json", wallet_json.as_str()),
    ] {
        assert_no_delay_leak(
            text,
            label,
            &[(delay1, after1), (delay2, after2)],
            &["claim_delay_s", "claim_after", CLAIM_DELAY_WHY],
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ── 6. Send-back & exit release delay path ───────────────────────────────────

struct U5SbEth {
    releasable_at: u64,
    leaves: Vec<[u8; 32]>,
    spent: bool,
}

impl EthSource for U5SbEth {
    fn describe(&self) -> String { "u5-sb-eth".into() }
    fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let sel = &data[..4];
        if sel == &util::selector("releasableAt(address,bytes32)") {
            Ok(eth::word_u64(self.releasable_at).to_vec())
        } else if sel == &util::selector("releaseNullifierSpent(bytes32)") {
            Ok(eth::word_u64(u64::from(self.spent)).to_vec())
        } else if sel == &util::selector("exitCount()") {
            Ok(eth::word_u64(self.leaves.len() as u64).to_vec())
        } else {
            Ok(vec![0u8; 32])
        }
    }
    fn block(&self, _: &str) -> Result<eth::BlockInfo, String> {
        Ok(eth::BlockInfo { number: 12_200_100, hash: format!("0x{:064x}", 12_200_100), timestamp: 1_800_300_000 })
    }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
    fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> { Ok(vec![]) }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
    fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
}

#[test]
fn u5_sendback_release_delay_legacy_exit_in_flight_and_no_draw_leak() {
    stand_in::reset();
    let start_s = 1_800_300_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("sendback-u5");
    let d = config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let recipient = [0x42u8; 20];
    let acct = lez::b58(&sha256(&[b"u5-sb-acct"]));
    let denom = 10_000_000_000_000_000u128;

    let k1 = sha256(&[b"u5-sb-k1"]);
    let k2 = sha256(&[b"u5-sb-k2"]);
    let k_leg = sha256(&[b"u5-sb-leg"]);
    let leaf1 = exit_leaf(&cfg_id, &[0; 20], denom, &wallet::exit_commitment(&k1, &recipient, &[0; 20], denom, 0, &cfg_id));
    let leaf2 = exit_leaf(&cfg_id, &[0; 20], denom, &wallet::exit_commitment(&k2, &recipient, &[0; 20], denom, 0, &cfg_id));
    let leaf_leg = exit_leaf(&cfg_id, &[0; 20], denom, &wallet::exit_commitment(&k_leg, &recipient, &[0; 20], denom, 0, &cfg_id));
    let root = merkle_root(&leaf1, 0, &merkle_path(&[leaf1, leaf2, leaf_leg], 0));
    let mut seal_bytes = [0x5au8; 260];
    seal_bytes[..4].copy_from_slice(&crate::withdraw::SELECTOR);
    let seal = hex0x(&seal_bytes);

    let mut cfg = Config::load(&dir);
    cfg.deployment = d.clone();
    cfg.save(&dir).unwrap();

    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(HashMap::new()),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![
            json!({ "ok": true, "id": "settle-1", "stage": "queued" }),
            json!({ "ok": true, "id": "settle-2", "stage": "queued" }),
        ]),
    });

    let vault_rel_at = start_s + 1_800; // vault's own delay ends 30 min after start_s
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5SbEth { releasable_at: vault_rel_at, leaves: vec![leaf1, leaf2, leaf_leg], spent: false }));
    b.relayed.rpc_override = Some(lez.clone());

    let put_sb = |b: &Bridge, id: &str, k: &[u8; 32], leaf: [u8; 32], idx: u64, rel_at: u64| {
        let mut all = b.store().load().unwrap();
        if !all["send_backs"].is_array() {
            all["send_backs"] = json!([]);
        }
        let code = WithdrawTo { chain_id: d.chain_id, vault: d.vault, recipient, fee_choice: 0 }.encode();
        all["send_backs"].as_array_mut().unwrap().push(json!({
            "id": id,
            "deployment": d.name,
            "vault": eth::addr_hex(&d.vault),
            "chain_id": d.chain_id,
            "eth_token": "0x0000000000000000000000000000000000000000",
            "symbol": "ETH",
            "decimals": 18,
            "denom_index": 0,
            "amount": denom.to_string(),
            "amount_text": "0.01 ETH",
            "account": format!("Public/{acct}"),
            "recipient": eth::addr_hex(&recipient),
            "withdraw_code": code,
            "key_index": idx,
            "max_relay_fee": "0",
            "exit_commitment": hex0x(&wallet::exit_commitment(k, &recipient, &[0; 20], denom, 0, &cfg_id)),
            "exit_leaf": hex0x(&leaf),
            "release_nullifier": hex0x(&wallet::release_nullifier(k)),
            "leaf_index": idx,
            "root": hex0x(&root),
            "releasable_at": rel_at,
            "seal": seal,
            "stage": "wrapped",
            "leaves_hex": [hex0x(&leaf1), hex0x(&leaf2), hex0x(&leaf_leg)],
        }));
        b.store().save(&all).unwrap();
    };
    put_sb(&b, "sb-early", &k1, leaf1, 0, vault_rel_at);
    put_sb(&b, "sb-wait", &k2, leaf2, 1, vault_rel_at);
    // Legacy exit: vault delay ended 2 hours BEFORE start_s, no release_after in positions.json!
    put_sb(&b, "sb-legacy", &k_leg, leaf_leg, 2, start_s - 7_200);

    // First read draws release_after in [vault_rel_at + 1, vault_rel_at + 86400] for sb-early & sb-wait,
    // and in [start_s + 1, start_s + 86400] for sb-legacy (NEVER in the past!).
    let st_e = ok(&b.send_back_status("sb-early".into()));
    let st_w = ok(&b.send_back_status("sb-wait".into()));
    let rel_after_e = st_e["release_after"].as_u64().expect("sb-early release_after");
    let rel_after_w = st_w["release_after"].as_u64().expect("sb-wait release_after");
    assert!((vault_rel_at + RELEASE_DELAY_MIN_S..=vault_rel_at + RELEASE_DELAY_MAX_S).contains(&rel_after_e), "{rel_after_e}");
    assert!((vault_rel_at + RELEASE_DELAY_MIN_S..=vault_rel_at + RELEASE_DELAY_MAX_S).contains(&rel_after_w), "{rel_after_w}");

    // Legacy exit with past releasable_at: first read draws future time from start_s!
    let mut b_leg = new_bridge(dir.clone());
    b_leg.eth_override = Some(Box::new(U5SbEth { releasable_at: start_s - 7_200, leaves: vec![leaf1, leaf2, leaf_leg], spent: false }));
    b_leg.relayed.rpc_override = Some(lez.clone());
    let st_leg = ok(&b_leg.send_back_status("sb-legacy".into()));
    let rel_after_leg = st_leg["release_after"].as_u64().expect("legacy release_after");
    assert!(
        (start_s + RELEASE_DELAY_MIN_S..=start_s + RELEASE_DELAY_MAX_S).contains(&rel_after_leg),
        "legacy exit must draw future time, got {rel_after_leg} vs start_s {start_s}"
    );
    assert_eq!(st_leg["stage"], "wrapped", "legacy exit must wait its privacy delay");
    assert!(err(&b_leg.send_back_release_code("sb-legacy".into())).contains("random privacy delay"));
    drop(b_leg);

    let delay_e = b.sb_get_pub("sb-early").unwrap()["release_delay_s"].as_u64().unwrap();
    let delay_w = b.sb_get_pub("sb-wait").unwrap()["release_delay_s"].as_u64().unwrap();

    // Reload Bridge and advance past vault_rel_at (but still before rel_after_e & rel_after_w).
    drop(b);
    clock.advance_s(1_800); // now_s == vault_rel_at
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5SbEth { releasable_at: vault_rel_at, leaves: vec![leaf1, leaf2, leaf_leg], spent: false }));
    b.relayed.rpc_override = Some(lez.clone());

    let st_e2 = ok(&b.send_back_status("sb-early".into()));
    assert_eq!(st_e2["release_after"], rel_after_e, "release_after must survive reload");
    assert_eq!(st_e2["stage"], "wrapped", "stage stays wrapped while random privacy delay is active");
    assert_eq!(st_e2["release_delay"]["waiting"], true);
    assert_eq!(st_e2["release_delay"]["why"], RELEASE_DELAY_WHY);
    assert_eq!(st_e2["privacy_report"]["privacy_delay"]["status"], "on");

    // send_backs() shows the same release_after.
    let sb_list = ok(&b.send_backs());
    let sb_row = sb_list["send_backs"].as_array().unwrap().iter().find(|r| r["id"] == "sb-early").unwrap();
    assert_eq!(sb_row["release_after"], rel_after_e);

    // Gate enforced on send_back_settle, send_back_release_code, and release()!
    assert!(err(&b.send_back_settle("sb-early".into(), json!({}).to_string())).contains("random privacy delay"));
    assert!(err(&b.send_back_settle("sb-early".into(), json!({ "claim_early": true }).to_string())).contains("confirm_weaker"));
    assert!(err(&b.send_back_release_code("sb-early".into())).contains("random privacy delay"));
    assert!(err(&b.release("sb-early".into(), "{}".into())).contains("random privacy delay"));

    // Confirmed claim_early on sb-early via send_back_settle (the proof is on this computer):
    b.test_receipt("sb-early");

    let settled_e = ok(&b.send_back_settle("sb-early".into(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(settled_e["claim_early_override"], true);
    assert_eq!(settled_e["privacy_report"]["privacy_delay"]["status"], "overridden");
    assert_eq!(b.sb_get_pub("sb-early").unwrap()["claim_early"], true);
    // Release code now works on sb-early too (override recorded); decoded ReleaseCode has no draw value.
    let rc_e = ok(&b.send_back_release_code("sb-early".into()));
    let rc_str = rc_e["release_code"].as_str().unwrap();
    assert!(rc_str.starts_with("logosrel1"));

    // In-flight settle_id is NOT blocked by delay even if claim_early is cleared!
    let mut rec_e2 = b.sb_get_pub("sb-early").unwrap();
    rec_e2.as_object_mut().unwrap().remove("claim_early");
    b.sb_put_pub(&rec_e2).unwrap();
    let in_flight_res = ok(&b.send_back_settle("sb-early".into(), "{}".into()));
    assert_eq!(in_flight_res["settle_id"], "settle-1");

    // sb-wait is STILL blocked until FakeClock advances past rel_after_w!
    assert!(err(&b.send_back_release_code("sb-wait".into())).contains("random privacy delay"));
    clock.advance_s(rel_after_w.saturating_sub(crate::delay::now_s()) + 1);
    let st_w_ready = ok(&b.send_back_status("sb-wait".into()));
    assert_eq!(st_w_ready["stage"], "releasable", "{st_w_ready}");
    let rc_w = ok(&b.send_back_release_code("sb-wait".into()));
    assert!(rc_w["release_code"].as_str().unwrap().starts_with("logosrel1"));

    // No draw values (raw OR formatted UTC time / duration text) in bridge_settle calls or ReleaseCode!
    let settle_calls: String = lez
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, _)| m == "bridge_settle")
        .map(|(_, p)| p.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let rc_w_str = rc_w["release_code"].as_str().unwrap();
    for (label, text) in [
        ("bridge_settle", settle_calls.as_str()),
        ("release_code_early", rc_str),
        ("release_code_wait", rc_w_str),
    ] {
        assert_no_delay_leak(
            text,
            label,
            &[(delay_e, rel_after_e), (delay_w, rel_after_w)],
            &["release_delay_s", "release_after", "release_base", RELEASE_DELAY_WHY],
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r34_item1_no_draw_before_ready_for_claims_sendback_and_redeem() {
    stand_in::reset();
    let t0 = 1_800_400_000u64;
    let clock = FakeClock::new(t0 * 1_000);

    // ── A. Send-back with no root yet: release() must NOT draw; later root at T+5h with
    //       releasable_at T+6h draws from T+6h so it still waits after vault delay ends.
    let dir_sb = temp_dir("r34-i1-sb");
    let d_sb = config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id_sb = util::hex32(&d_sb.cfg_id).unwrap();
    let mut cfg = Config::load(&dir_sb);
    cfg.deployment = d_sb.clone();
    cfg.save(&dir_sb).unwrap();
    let recipient = [0x42u8; 20];
    let acct = lez::b58(&sha256(&[b"r34-i1-acct"]));
    let denom = 10_000_000_000_000_000u128;
    let k = sha256(&[b"r34-i1-sb-k"]);
    let leaf = exit_leaf(&cfg_id_sb, &[0; 20], denom, &wallet::exit_commitment(&k, &recipient, &[0; 20], denom, 0, &cfg_id_sb));
    let root = merkle_root(&leaf, 0, &merkle_path(&[leaf], 0));
    let mut seal_bytes = [0x5au8; 260];
    seal_bytes[..4].copy_from_slice(&crate::withdraw::SELECTOR);
    let seal = hex0x(&seal_bytes);

    let mut b_sb = new_bridge(dir_sb.clone());
    let mut all = b_sb.store().load().unwrap();
    all["send_backs"] = json!([{
        "id": "sb-noroot",
        "deployment": d_sb.name,
        "vault": eth::addr_hex(&d_sb.vault),
        "chain_id": d_sb.chain_id,
        "eth_token": "0x0000000000000000000000000000000000000000",
        "symbol": "ETH",
        "decimals": 18,
        "denom_index": 0,
        "amount": denom.to_string(),
        "amount_text": "0.01 ETH",
        "account": format!("Public/{acct}"),
        "recipient": eth::addr_hex(&recipient),
        "key_index": 0,
        "max_relay_fee": "0",
        "exit_commitment": hex0x(&wallet::exit_commitment(&k, &recipient, &[0; 20], denom, 0, &cfg_id_sb)),
        "exit_leaf": hex0x(&leaf),
        "release_nullifier": hex0x(&wallet::release_nullifier(&k)),
        "stage": "burned",
    }]);
    // Also add a burned redeem piece with exits_possible: true and no releasable_at yet.
    all["redeems"] = json!([{
        "id": "red-i1",
        "symbol": "ETH",
        "eth_to": eth::addr_hex(&recipient),
        "exits_possible": true,
        "pieces": [{
            "denom_text": "0.01",
            "receive_text": "0.01",
            "relay_fee_text": "0",
            "relay_fee": "0",
            "from_kind": "private",
            "exit_commitment": hex0x(&wallet::exit_commitment(&k, &recipient, &[0; 20], denom, 0, &cfg_id_sb)),
            "burned": true,
        }]
    }]);
    b_sb.store().save(&all).unwrap();

    // 1. release(sb-noroot) at T: refuses plainly and writes NO draw!
    let e_sb = err(&b_sb.release("sb-noroot".into(), "{}".into()));
    assert!(e_sb.contains("the wait starts once the exit can be released"), "{e_sb}");
    let sb_after = b_sb.sb_get_pub("sb-noroot").unwrap();
    assert!(sb_after["release_after"].is_null(), "must not draw before root: {sb_after}");
    assert!(sb_after["release_delay_s"].is_null(), "must not draw before root: {sb_after}");

    // 2. Redeem piece with no releasable_at: exits() does NOT draw, release() returns release_unavailable and does NOT draw!
    let ex1 = ok(&b_sb.exits());
    assert!(ex1["exits"][0].get("release_after").is_none());
    let r_red = ok(&b_sb.release("red-i1-0".into(), "{}".into()));
    assert_eq!(r_red["available"], false, "{r_red}");
    assert!(r_red["what_happens_next"].as_str().unwrap_or("").contains("proved update"), "{r_red}");
    let red_stored = b_sb.store().redeem("red-i1").unwrap();
    assert!(red_stored["pieces"][0].get("release_after").is_none(), "redeem piece must not draw before releasable_at: {red_stored}");

    // 3. Five hours later (T+5h), root lands with releasable_at = T+6h: send-back draws from T+6h!
    clock.advance_s(5 * 3_600);
    let vault_rel_at = t0 + 6 * 3_600;
    let mut sb_rec = b_sb.sb_get_pub("sb-noroot").unwrap();
    sb_rec["root"] = json!(hex0x(&root));
    sb_rec["leaf_index"] = json!(0);
    sb_rec["releasable_at"] = json!(vault_rel_at);
    sb_rec["seal"] = json!(seal);
    sb_rec["stage"] = json!("wrapped");
    b_sb.sb_put_pub(&sb_rec).unwrap();

    // Advance to T+6h (vault delay ends): release() draws anchored on vault_rel_at, so it STILL refuses!
    clock.advance_s(3_600);
    let e_wait_sb = err(&b_sb.release("sb-noroot".into(), "{}".into()));
    assert!(e_wait_sb.contains("random privacy delay"), "{e_wait_sb}");
    let sb_drawn = b_sb.sb_get_pub("sb-noroot").unwrap();
    let rel_after_sb = sb_drawn["release_after"].as_u64().expect("drawn once root known");
    let delay_sb = sb_drawn["release_delay_s"].as_u64().expect("drawn offset");
    assert_eq!(rel_after_sb, vault_rel_at + delay_sb);
    assert!(rel_after_sb > vault_rel_at, "must wait privacy delay AFTER vault delay ends");

    // 4. Same rule for redeem piece once releasable_at is known: draws anchored on releasable_at and re-anchors if later.
    let mut all_r = b_sb.store().load().unwrap();
    all_r["redeems"][0]["pieces"][0]["releasable_at"] = json!(vault_rel_at);
    b_sb.store().save(&all_r).unwrap();
    let ex2 = ok(&b_sb.exits());
    let red_after = ex2["exits"][0]["release_after"].as_u64().expect("redeem piece draws once releasable_at known");
    let red_delay = b_sb.store().redeem("red-i1").unwrap()["pieces"][0]["release_delay_s"].as_u64().unwrap();
    assert_eq!(red_after, vault_rel_at + red_delay);
    let e_red_wait = err(&b_sb.release("red-i1-0".into(), "{}".into()));
    assert!(e_red_wait.contains("random privacy delay"), "{e_red_wait}");
    // If releasable_at moves later on the redeem piece, re-anchors with the exact same offset!
    let mut all_r2 = b_sb.store().load().unwrap();
    let later_rel = vault_rel_at + 7_200;
    all_r2["redeems"][0]["pieces"][0]["releasable_at"] = json!(later_rel);
    b_sb.store().save(&all_r2).unwrap();
    let ex3 = ok(&b_sb.exits());
    assert_eq!(ex3["exits"][0]["release_after"], later_rel + red_delay);
    let _ = std::fs::remove_dir_all(&dir_sb);

    // ── B. Names Wallet private claim & CLI claim: final deposit NOT yet under anchor must NOT draw!
    //       Once anchored 5h later, draw counts from anchoring time (T+5h), not from earlier failed call.
    let t_claim = crate::delay::now_s();
    let dir_n = temp_dir("r34-i1-names");
    let dep = Deployment::from_json(&serde_json::from_str::<Value>(V8_FIXTURE).unwrap()).unwrap();
    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let tok = &dep.tokens[1];
    let denom_u = tok.denoms[0];
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();
    let s1 = sha256(&[b"r34-i1-unanchored-1"]);
    let c1 = attested::commitment(&s1, &claimer, &tok.eth_token, denom_u, &cfg_id);
    let l1 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom_u, &c1);
    let r1 = merkle_root(&l1, 0, &merkle_path(&[l1], 0));
    let slot = attested::deposit_root_slot_key(&r1, 83);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&dep.vault, &slot, 1);

    // Anchor at block 12_200_200, deposit at block 12_200_250 (finalized at 12_200_300, NOT under anchor!).
    let mut header_old = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0", "number": format!("0x{:x}", 12_200_200u64), "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208", "timestamp": "0x6b2bc4d4", "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)), "nonce": "0x0000000000000000", "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)), "blobGasUsed": "0x0", "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let anchor_old = util::keccak(&attested::encode_header_rlp(&header_old).unwrap());
    header_old["hash"] = json!(hex0x(&anchor_old));
    let deposit_logs = vec![cli_deposit_log(&tok.eth_token, &c1, 0, &r1, 12_200_250)];

    let make_lez = |anchor_hash: [u8; 32]| {
        let bp = util::lez_account(&dep.bridge_program).unwrap();
        let ap = util::lez_account(&dep.attest_program).unwrap();
        let ai = util::hex32(&dep.attest_instance).unwrap();
        let mut store_bytes = Vec::new();
        store_bytes.extend_from_slice(&ai);
        store_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
        store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
        store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
        for b in [0x11u8, 0x22, 0x33, 0x44] { store_bytes.extend_from_slice(&[b; 32]); }
        store_bytes.extend_from_slice(&anchor_hash);
        store_bytes.push(0); store_bytes.push(0);
        store_bytes.extend_from_slice(&[0x55; 32]);
        store_bytes.push(0);
        store_bytes.extend_from_slice(&180u64.to_le_bytes());
        let mut anchor_bytes = Vec::new();
        anchor_bytes.extend_from_slice(&ai);
        anchor_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
        anchor_bytes.push(0);
        anchor_bytes.extend_from_slice(&anchor_hash);
        anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
        anchor_bytes.extend_from_slice(&[0x44; 32]);
        anchor_bytes.push(0);
        let mut accounts = HashMap::new();
        accounts.insert(
            lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
            json!({ "nonce": 0, "data": { "actor_states": { dep.bridge_program.clone(): bytes_json(&encode_v8_config(&dep)), lez::NATIVE: bytes_json(&100_000_000u128.to_le_bytes()) } } }),
        );
        accounts.insert(lez::b58(&lez::attest_store_pda(&ap, &ai)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&store_bytes) } } }));
        accounts.insert(lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&anchor_bytes) } } }));
        Arc::new(U5Lez {
            accounts: Mutex::new(accounts),
            channel: dep.bridge["lez_chain_id"].as_str().unwrap().trim_start_matches("0x").to_owned(),
            calls: Mutex::new(vec![]),
            relay_replies: Mutex::new(vec![]),
            settle_replies: Mutex::new(vec![]),
        })
    };

    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer_str}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));

    let mut b_n = new_bridge(dir_n.clone());
    b_n.eth_override = Some(Box::new(U5NamesEth {
        chain_id: dep.chain_id,
        deposit_logs: deposit_logs.clone(),
        header_json: header_old.clone(),
        proof_json: proof_json.clone(),
        latest: 12_200_350,
        finalized: 12_200_300,
    }));
    b_n.relayed.rpc_override = Some(make_lez(anchor_old));
    ok(&b_n.use_deployment(V8_FIXTURE.to_owned()));
    let mut row = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom_u, claimer_str, "private", &hex0x(&c1), &hex0x(&s1), "imported");
    row["chain_id"] = json!(dep.chain_id); row["vault"] = json!(eth::addr_hex(&dep.vault)); row["deployment"] = json!(dep.name);
    let dep_id = row["id"].as_str().unwrap().to_owned();
    b_n.store().put_deposit(row).unwrap();

    // Calling names_claim while deposit is final but NOT under anchor must fail AND must NOT draw!
    let e_unanc = err(&b_n.claim(dep_id.clone(), "{}".into()));
    assert!(!e_unanc.contains("random privacy delay"), "unanchored deposit must fail on anchor, not delay: {e_unanc}");
    let stored_unanc = b_n.store().deposit(&dep_id).unwrap();
    assert!(stored_unanc["claim_after"].is_null(), "names_claim must not draw before anchor: {stored_unanc}");
    assert!(stored_unanc["claim_delay_s"].is_null(), "names_claim must not draw before anchor: {stored_unanc}");

    // 5 hours later, anchor advances past 12_200_250 (to 12_200_260): NOW draw counts from T+5h!
    clock.advance_s(5 * 3_600);
    let t_anchored = crate::delay::now_s();
    assert_eq!(t_anchored, t_claim + 5 * 3_600);
    let mut header_new = header_old.clone();
    header_new["number"] = json!(format!("0x{:x}", 12_200_260u64));
    let anchor_new = util::keccak(&attested::encode_header_rlp(&header_new).unwrap());
    header_new["hash"] = json!(hex0x(&anchor_new));
    b_n.eth_override = Some(Box::new(U5NamesEth {
        chain_id: dep.chain_id,
        deposit_logs: deposit_logs.clone(),
        header_json: header_new,
        proof_json: proof_json.clone(),
        latest: 12_200_350,
        finalized: 12_200_300,
    }));
    b_n.relayed.rpc_override = Some(make_lez(anchor_new));
    b_n.registry_cache = None;

    let e_now_wait = err(&b_n.claim(dep_id.clone(), "{}".into()));
    assert!(e_now_wait.contains("random privacy delay"), "{e_now_wait}");
    let stored_anc = b_n.store().deposit(&dep_id).unwrap();
    let after_anc = stored_anc["claim_after"].as_u64().expect("drawn once anchored");
    assert!(
        (t_anchored + CLAIM_DELAY_MIN_S..=t_anchored + CLAIM_DELAY_MAX_S).contains(&after_anc),
        "draw must count from anchoring time {t_anchored}, got {after_anc}"
    );
    let _ = std::fs::remove_dir_all(&dir_n);

    // ── C. CLI claim path (real send): final deposit NOT yet under anchor must NOT draw!
    let (dir_c, _capture, id_c, _id2, _dep_c, mut eth_c, lez_c) = setup_cli_claim_world("r34-i1-cli");
    // Move deposit 0's block to 12_200_250 (finalized at 12_200_300, above anchor at 12_200_200).
    eth_c.deposit_logs[0]["blockNumber"] = json!(format!("0x{:x}", 12_200_250u64));
    let mut b_c = new_bridge(dir_c.clone());
    b_c.eth_override = Some(Box::new(eth_c));
    b_c.relayed.rpc_override = Some(lez_c);
    let e_cli_unanc = b_c.claim_with_mode(&id_c, &json!({}), false, None).unwrap_err();
    assert!(e_cli_unanc.contains("newer than the attestation's latest anchor"), "{e_cli_unanc}");
    let stored_c = b_c.store().deposit(&id_c).unwrap();
    assert!(stored_c["claim_after"].is_null(), "claim_now must not draw before claim_material is ready: {stored_c}");
    assert!(stored_c["claim_delay_s"].is_null(), "claim_now must not draw before claim_material is ready: {stored_c}");
    let _ = std::fs::remove_dir_all(&dir_c);
}

#[test]
fn r34_item2_dry_run_never_draws_gates_or_records_and_checks_claimed_first() {
    let start_s = 1_800_500_000u64;
    let _clock = FakeClock::new(start_s * 1_000);
    let (dir, _capture, id1, id2, _dep, eth, lez) = setup_cli_claim_world("r34-i2-dry");
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(eth));
    b.relayed.rpc_override = Some(lez);

    // 1. Fresh anchored deposit: dry run via claim() with claim_early + confirm_weaker
    //    must succeed, MUST NOT draw, and MUST NOT record claim_early!
    let dry_job = ok(&b.claim(id1.clone(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(dry_job["dry_run"], true);
    let jid1 = dry_job["id"].as_str().unwrap().to_owned();
    for _ in 0..40 {
        if ok(&b.job(jid1.clone()))["state"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let stored1 = b.store().deposit(&id1).unwrap();
    assert!(stored1["claim_after"].is_null(), "dry run must never draw: {stored1}");
    assert!(stored1["claim_delay_s"].is_null(), "dry run must never draw: {stored1}");
    assert!(stored1["claim_early"].is_null(), "dry run must never record claim_early: {stored1}");

    // Dry run without claim_early or confirm_weaker also is NOT gated.
    let dry_job2 = ok(&b.claim(id1.clone(), "{}".into()));
    let jid2 = dry_job2["id"].as_str().unwrap().to_owned();
    for _ in 0..40 {
        if ok(&b.job(jid2.clone()))["state"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(b.store().deposit(&id1).unwrap()["claim_after"].is_null());

    // 2. Subsequent REAL claim on id1 must STILL be gated by the random delay (simulated claim_early did not unlock it!).
    let e_real = b.claim_with_mode(&id1, &json!({}), false, None).unwrap_err();
    assert!(e_real.contains("random privacy delay"), "real claim after dry-run claim_early must still wait: {e_real}");
    assert!(b.store().deposit(&id1).unwrap()["claim_early"].is_null());

    // 3. Claimed deposit (id2 marked claimed: true, no draw): BOTH dry run and real claim
    //    must fail with "claimed already" FIRST and MUST NOT draw!
    let mut d2 = b.store().deposit(&id2).unwrap();
    d2["claimed"] = json!(true);
    b.store().put_deposit(d2).unwrap();
    let e_dry_claimed = err(&b.claim(id2.clone(), "{}".into()));
    assert!(e_dry_claimed.contains("claimed already"), "dry run on claimed deposit must say claimed already: {e_dry_claimed}");
    assert!(b.store().deposit(&id2).unwrap()["claim_after"].is_null(), "claimed deposit must not draw on dry run");
    let e_real_claimed = b.claim_with_mode(&id2, &json!({}), false, None).unwrap_err();
    assert!(e_real_claimed.contains("claimed already"), "{e_real_claimed}");
    assert!(b.store().deposit(&id2).unwrap()["claim_after"].is_null());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r34_item3_reimport_deposit_keeps_drawn_delay_and_override() {
    let start_s = 1_800_600_000u64;
    let _clock = FakeClock::new(start_s * 1_000);
    let (dir, _capture, id1, id2, dep, eth, lez) = setup_cli_claim_world("r34-i3-reimport");
    let d1_before = {
        let b = new_bridge(dir.clone());
        b.store().deposit(&id1).unwrap()
    };
    let d2_before = {
        let b = new_bridge(dir.clone());
        b.store().deposit(&id2).unwrap()
    };
    let c1_hex = d1_before["commitment"].as_str().unwrap().to_owned();
    let s1_hex = d1_before["secret"].as_str().unwrap().to_owned();
    let c2_hex = d2_before["commitment"].as_str().unwrap().to_owned();
    let s2_hex = d2_before["secret"].as_str().unwrap().to_owned();
    let acct = d1_before["account"].as_str().unwrap().to_owned();

    // Update the fake CLI script to answer `commitment` with c1_hex or c2_hex depending on --secret-file contents.
    let cli_path = dir.join("fake-lez-bridge");
    let mut script = std::fs::read_to_string(&cli_path).unwrap();
    let extra = format!(
        "commitment)\n\
         SF=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = \"--secret-file\" ]; then SF=\"$2\"; shift 2; else shift; fi\n\
         done\n\
         SEC=$(cat \"$SF\")\n\
         if [ \"$SEC\" = \"{s1_hex}\" ]; then echo '{c1_hex}'; else echo '{c2_hex}'; fi\n\
         exit 0\n\
         ;;\n"
    );
    script = script.replacen("*)", &format!("{extra}*)"), 1);
    std::fs::write(&cli_path, script).unwrap();

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(eth));
    b.relayed.rpc_override = Some(lez);

    // Draw for id1 and id2, and record claim_early override on id2 + claimed on id2.
    let st1 = crate::delay::ensure_deposit_claim_after(&b.store(), &id1, start_s).unwrap();
    let st2 = crate::delay::ensure_deposit_claim_after(&b.store(), &id2, start_s).unwrap();
    crate::delay::record_deposit_claim_early(&b.store(), &id2, start_s + 10).unwrap();
    let mut d2_c = b.store().deposit(&id2).unwrap();
    d2_c["claimed"] = json!(true);
    b.store().put_deposit(d2_c).unwrap();

    // 1. Re-import id1 via import_deposit: keeps exact claim_after and claim_delay_s (never redraws!).
    let re1 = ok(&b.import_deposit(
        json!({ "secret": s1_hex, "token": "dUSDC", "denom_index": 0, "account": acct }).to_string(),
    ));
    assert_eq!(re1["claim_after"], st1.ready_at, "import_deposit return view must preserve claim_after: {re1}");
    let after1 = b.store().deposit(&id1).unwrap();
    assert_eq!(after1["claim_after"], st1.ready_at);
    assert_eq!(after1["claim_delay_s"], st1.delay_s.unwrap());

    // 2. Re-import id2 via import_deposit: keeps claim_after, claim_delay_s, claim_early, claim_early_at, and claimed!
    let re2 = ok(&b.import_deposit(
        json!({ "secret": s2_hex, "token": "dUSDC", "denom_index": 0, "account": acct }).to_string(),
    ));
    assert_eq!(re2["claim_after"], st2.ready_at);
    assert_eq!(re2["claim_early"], true);
    let after2 = b.store().deposit(&id2).unwrap();
    assert_eq!(after2["claim_after"], st2.ready_at);
    assert_eq!(after2["claim_delay_s"], st2.delay_s.unwrap());
    assert_eq!(after2["claim_early"], true);
    assert_eq!(after2["claim_early_at"], start_s + 10);
    assert_eq!(after2["claimed"], true);

    // 3. Direct store.put_deposit(fresh_row) also preserves all drawn fields and override.
    let fresh = store::new_deposit(&eth::addr_hex(&dep.tokens[1].eth_token), "dUSDC", 0, dep.tokens[1].denoms[0], &acct, "private", &c2_hex, &s2_hex, "imported");
    b.store().put_deposit(fresh).unwrap();
    let after2_put = b.store().deposit(&id2).unwrap();
    assert_eq!(after2_put["claim_after"], st2.ready_at);
    assert_eq!(after2_put["claim_delay_s"], st2.delay_s.unwrap());
    assert_eq!(after2_put["claim_early"], true);
    assert_eq!(after2_put["claim_early_at"], start_s + 10);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r34_item4_fixtures_claim_and_release_delay_keys_match_module() {
    let sample = crate::delay::DelayState {
        delay_s: Some(3_600),
        ready_at: 1_800_003_600,
        early_override: false,
        early_override_at: None,
    };
    let sorted_keys = |v: &Value| -> Vec<String> {
        let mut ks: Vec<String> = v.as_object().expect("json object").keys().cloned().collect();
        ks.sort();
        ks
    };
    let claim_keys = sorted_keys(&sample.to_claim_json(1_800_000_000));
    let release_keys = sorted_keys(&sample.to_release_json(1_800_000_000));

    fn walk(v: &Value, where_: &str, claim_keys: &[String], release_keys: &[String], checked: &mut usize) {
        match v {
            Value::Array(arr) => {
                for (i, item) in arr.iter().enumerate() {
                    walk(item, &format!("{where_}[{i}]"), claim_keys, release_keys, checked);
                }
            }
            Value::Object(map) => {
                for (k, val) in map {
                    if k == "claim_delay" && val.is_object() {
                        let mut ks: Vec<String> = val.as_object().unwrap().keys().cloned().collect();
                        ks.sort();
                        assert_eq!(ks, claim_keys, "{where_}.claim_delay keys must match module's to_claim_json");
                        *checked += 1;
                    } else if k == "release_delay" && val.is_object() {
                        let mut ks: Vec<String> = val.as_object().unwrap().keys().cloned().collect();
                        ks.sort();
                        assert_eq!(ks, release_keys, "{where_}.release_delay keys must match module's to_release_json");
                        *checked += 1;
                    } else {
                        walk(val, &format!("{where_}.{k}"), claim_keys, release_keys, checked);
                    }
                }
            }
            _ => {}
        }
    }

    let fx_dir = PathBuf::from(format!("{}/../../fixtures/v2-demo", env!("CARGO_MANIFEST_DIR")));
    let mut checked = 0usize;
    for entry in std::fs::read_dir(&fx_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let name = path.file_name().unwrap().to_string_lossy();
        walk(&v, &name, &claim_keys, &release_keys, &mut checked);
    }
    assert!(checked >= 3, "expected to check at least 3 fixture delay objects, checked {checked}");
}

#[test]
fn r34_item6_receive_status_matches_gate_and_receives_computes_fresh_countdown() {
    stand_in::reset();
    let start_s = 1_800_700_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("r34-i6-recv");
    let d = config::builtin("bridge-test-network").unwrap();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let bridge_str = "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7";
    let bridge_b = util::lez_account(bridge_str).unwrap();
    let claimer_b = sha256(&[b"r34-i6-claimer"]);
    let claimer = lez::b58(&claimer_b);
    let k1 = sha256(&[b"r34-i6-k1"]);
    let c1 = wallet::deposit_commitment(&k1, &claimer_b, &[0; 20], 10u128.pow(16), &cfg_id);
    let l1 = store::deposit_leaf(&cfg_id, &[0; 20], 10u128.pow(16), &c1);
    let r1 = merkle_root(&l1, 0, &merkle_path(&[l1], 0));
    let base = 12_200_000u64;
    let logs = vec![cli_deposit_log(&[0; 20], &c1, 0, &r1, base + 100)];
    let mut accounts = HashMap::new();
    accounts.insert(lez::b58(&lez::pda(&bridge_b, &lez::CONFIG_SEED)), json!({ "nonce": 0, "data": { "actor_states": { bridge_str: bytes_json(&relayed_config_bytes(&d)) } } }));
    accounts.insert(lez::b58(&lez::pda(&bridge_b, &lez::root_seed(&r1))), json!({ "nonce": 0, "data": { "actor_states": { bridge_str: [1] } } }));
    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(accounts),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });
    let mut cfg = Config::load(&dir);
    cfg.deployment = d.clone();
    cfg.save(&dir).unwrap();
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5CliEth { logs, latest: base + 250, finalized: base + 200 }));
    b.relayed.rpc_override = Some(lez);

    let mut row = store::new_deposit(&eth::addr_hex(&[0; 20]), "ETH", 0, 10u128.pow(16), &claimer, "public", &hex0x(&c1), "", "wallet");
    let o = row.as_object_mut().unwrap();
    o.remove("secret");
    o.insert("key_index".into(), json!(0));
    o.insert("derivation".into(), json!("names-app"));
    o.insert("nullifier".into(), json!(hex0x(&claim_nullifier(&k1, &claimer_b, &[0; 20], 10u128.pow(16)))));
    o.insert("nullifier_pre_fix".into(), json!(hex0x(&claim_nullifier_pre_fix(&k1))));
    o.insert("deployment".into(), json!(d.name));
    o.insert("chain_id".into(), json!(d.chain_id));
    o.insert("vault".into(), json!(eth::addr_hex(&d.vault)));
    b.store().put_deposit(row).unwrap();
    let dep_id = store::deposit_id(&hex0x(&c1));

    // 1. While waiting its privacy delay, receive_status must NOT say "claimable":
    //    says stage "waiting" and "Waiting (privacy), ready at <time>".
    let st = b.receive_status_now(&dep_id).unwrap();
    let ready_at = st["claim_after"].as_u64().expect("claim_after drawn");
    let expected_utc = crate::delay::format_utc_time(ready_at);
    assert_eq!(st["stage"], "waiting", "must not say claimable while gate refuses: {st}");
    let txt = st["text"].as_str().unwrap();
    assert!(txt.contains(&format!("Waiting (privacy), ready at {expected_utc}")), "{txt}");

    // 2. positions.json must NOT freeze "(in X)" or "Waiting (privacy)" into receive.text!
    let persisted = b.store().deposit(&dep_id).unwrap();
    let stored_text = persisted["receive"]["text"].as_str().unwrap();
    assert!(!stored_text.contains("(in "), "must not freeze countdown into positions.json: {stored_text}");
    assert!(!stored_text.contains("Waiting (privacy)"), "must not freeze waiting banner into positions.json: {stored_text}");

    // 3. Advance clock by 30 min (no chain read!): receives() computes fresh remaining_s and text!
    let rem_before = ready_at - start_s;
    clock.advance_s(1_800);
    let rec1 = b.receives_now().unwrap();
    let row1 = &rec1["receives"][0];
    assert_eq!(row1["stage"], "waiting");
    assert_eq!(row1["claim_delay"]["remaining_s"], rem_before - 1_800);
    let fresh_dur = util::duration_text(rem_before - 1_800);
    assert!(row1["text"].as_str().unwrap().contains(&format!("(in {fresh_dur})")), "{}", row1["text"]);

    // 4. Advance clock past ready_at (no chain read!): receives() transitions cleanly to "claimable" without stale waiting text!
    clock.advance_s((ready_at - crate::delay::now_s()) + 1);
    let rec2 = b.receives_now().unwrap();
    let row2 = &rec2["receives"][0];
    assert_eq!(row2["stage"], "claimable", "{row2}");
    assert!(!row2["text"].as_str().unwrap().contains("Waiting (privacy)"), "{row2}");
    let st_ready = b.receive_status_now(&dep_id).unwrap();
    assert_eq!(st_ready["stage"], "claimable", "{st_ready}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r34_item8_resent_proposal_after_round28_marker_keeps_existing_draw_and_never_starts_new_wait() {
    stand_in::reset();
    let start_s = 1_800_800_000u64;
    let clock = FakeClock::new(start_s * 1_000);

    // ── A. Names Wallet private claim (`names_claim` + `private_uncertain`) ──
    let dir_n = temp_dir("r34-i8-names");
    let dep = Deployment::from_json(&serde_json::from_str::<Value>(V8_FIXTURE).unwrap()).unwrap();
    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let tok = &dep.tokens[1];
    let denom = tok.denoms[0];
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();
    let s1 = sha256(&[b"r34-i8-n1"]);
    let s2 = sha256(&[b"r34-i8-n2"]);
    let c1 = attested::commitment(&s1, &claimer, &tok.eth_token, denom, &cfg_id);
    let c2 = attested::commitment(&s2, &claimer, &tok.eth_token, denom, &cfg_id);
    let l1 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c1);
    let l2 = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c2);
    let r1 = merkle_root(&l1, 0, &merkle_path(&[l1], 0));
    let r2 = merkle_root(&l2, 1, &merkle_path(&[l1, l2], 1));
    let slot = attested::deposit_root_slot_key(&r2, 83);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&dep.vault, &slot, 1);
    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0", "number": format!("0x{:x}", 12_200_200u64), "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208", "timestamp": "0x6b2bc4d4", "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)), "nonce": "0x0000000000000000", "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)), "blobGasUsed": "0x0", "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let anchor_hash = util::keccak(&attested::encode_header_rlp(&header_json).unwrap());
    header_json["hash"] = json!(hex0x(&anchor_hash));
    let deposit_logs = vec![
        cli_deposit_log(&tok.eth_token, &c1, 0, &r1, 12_200_100),
        cli_deposit_log(&tok.eth_token, &c2, 1, &r2, 12_200_101),
    ];
    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let ap = util::lez_account(&dep.attest_program).unwrap();
    let ai = util::hex32(&dep.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    for b in [0x11u8, 0x22, 0x33, 0x44] { store_bytes.extend_from_slice(&[b; 32]); }
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); store_bytes.push(0);
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());
    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);
    let mut accounts = HashMap::new();
    accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        json!({ "nonce": 0, "data": { "actor_states": { dep.bridge_program.clone(): bytes_json(&encode_v8_config(&dep)), lez::NATIVE: bytes_json(&100_000_000u128.to_le_bytes()) } } }),
    );
    accounts.insert(lez::b58(&lez::attest_store_pda(&ap, &ai)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&store_bytes) } } }));
    accounts.insert(lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&anchor_bytes) } } }));
    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(accounts),
        channel: dep.bridge["lez_chain_id"].as_str().unwrap().trim_start_matches("0x").to_owned(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer_str}"), "account_kind": "private" }] }));
    stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));
    stand_in::answer("request_status", json!({ "request": "req-i8", "state": "running", "phase": "prove" }));

    let mut b = new_bridge(dir_n.clone());
    b.eth_override = Some(Box::new(U5NamesEth { chain_id: dep.chain_id, deposit_logs, header_json, proof_json, latest: 12_200_350, finalized: 12_200_300 }));
    b.relayed.rpc_override = Some(lez);
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));

    let mut row1 = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer_str, "private", &hex0x(&c1), &hex0x(&s1), "imported");
    row1["chain_id"] = json!(dep.chain_id); row1["vault"] = json!(eth::addr_hex(&dep.vault)); row1["deployment"] = json!(dep.name);
    let id1 = row1["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(row1).unwrap();

    // Case A1: Deposit with existing draw whose wait already passed gets NoAnswer -> resent with after_uncertain keeps exact draw and succeeds!
    let plan1 = ok(&b.claim_plan(id1.clone()));
    let after1 = plan1["claim_after"].as_u64().unwrap();
    clock.advance_s(after1.saturating_sub(crate::delay::now_s()) + 1);
    stand_in::script("propose_private_call", vec![stand_in::transport_err("timed out")]);
    let e_na = err(&b.claim(id1.clone(), "{}".into()));
    assert!(e_na.contains("doesn't propose it again"), "{e_na}");
    stand_in::answer("propose_private_call", json!({ "request": "req-i8-1", "state": "pending", "check": "ready" }));
    let j1 = ok(&b.claim(id1.clone(), json!({ "after_uncertain": true }).to_string()));
    assert_eq!(j1["state"], "running");
    assert_eq!(b.store().deposit(&id1).unwrap()["claim_after"], after1, "must keep existing draw");

    // Case A2: Deposit with a pre-existing Round 28 private_uncertain marker and NO draw in positions.json ->
    //          resending with after_uncertain must NOT start a new 1-48 h wait!
    let mut row2 = store::new_deposit(&eth::addr_hex(&tok.eth_token), "dUSDC", 0, denom, claimer_str, "private", &hex0x(&c2), &hex0x(&s2), "imported");
    row2["chain_id"] = json!(dep.chain_id); row2["vault"] = json!(eth::addr_hex(&dep.vault)); row2["deployment"] = json!(dep.name);
    let id2 = row2["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(row2).unwrap();
    let mut wst = b.wstate().unwrap();
    wst["private_uncertain"] = json!({ format!("claim:{id2}"): crate::retry::clock::now_ms() });
    b.put_wstate(&wst).unwrap();
    stand_in::answer("propose_private_call", json!({ "request": "req-i8-2", "state": "pending", "check": "ready" }));
    let j2 = ok(&b.claim(id2.clone(), json!({ "after_uncertain": true }).to_string()));
    assert_eq!(j2["state"], "running", "resent proposal after R28 marker must not start a new 1-48h wait: {j2}");
    assert!(b.store().deposit(&id2).unwrap()["claim_after"].is_null(), "must not start a new wait on R28 resend");
    let _ = std::fs::remove_dir_all(&dir_n);

    // ── B. Relayed claim (`relayed_check_now` + `relayed_claim_now` + `relay_uncertain`) ──
    stand_in::reset();
    let dir_r = temp_dir("r34-i8-relayed");
    let dr = config::builtin("bridge-test-network").unwrap();
    let cfg_id_r = util::hex32(&dr.cfg_id).unwrap();
    let bridge_str = "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7";
    let tp_str = "3gF78HRJNCfabkWFiszahVVacq181aU8SSGua8Cj9ZE4";
    let bridge_b = util::lez_account(bridge_str).unwrap();
    let r_claimer_b = sha256(&[b"r34-i8-rel-claimer"]);
    let r_claimer = lez::b58(&r_claimer_b);
    let rk1 = sha256(&[b"r34-i8-rk1"]);
    let rc1 = wallet::deposit_commitment(&rk1, &r_claimer_b, &[0; 20], 10u128.pow(16), &cfg_id_r);
    let rl1 = store::deposit_leaf(&cfg_id_r, &[0; 20], 10u128.pow(16), &rc1);
    let rr1 = merkle_root(&rl1, 0, &merkle_path(&[rl1], 0));
    let base = 12_200_000u64;
    let r_logs = vec![cli_deposit_log(&[0; 20], &rc1, 0, &rr1, base + 100)];
    let mut r_accts = HashMap::new();
    r_accts.insert(lez::b58(&lez::pda(&bridge_b, &lez::CONFIG_SEED)), json!({ "nonce": 0, "data": { "actor_states": { bridge_str: bytes_json(&relayed_config_bytes(&dr)) } } }));
    r_accts.insert(lez::b58(&lez::pda(&bridge_b, &lez::root_seed(&rr1))), json!({ "nonce": 0, "data": { "actor_states": { bridge_str: [1] } } }));
    let r_lez = Arc::new(U5Lez {
        accounts: Mutex::new(r_accts),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });
    let file_r = json!({
        "format": "logos-bridge-claim", "version": 1, "warning": "…", "network": "Sepolia", "chainId": "11155111",
        "vault": "0x8c8b2664de28e5287158db4db65d448638871b74", "cfgId": dr.cfg_id,
        "token": { "address": "0x0000000000000000000000000000000000000000", "symbol": "ETH", "decimals": 18 },
        "denominationIndex": 0, "amount": "10000000000000000", "amountText": "0.01 ETH",
        "logosAccount": format!("Public/{r_claimer}"), "claimKey": hex0x(&rk1), "commitment": hex0x(&rc1),
        "createdAt": "2026-11-14T00:00:00Z",
        "deposit": { "tx": format!("0x{:064x}", 10u64), "block": (base + 100).to_string(), "leafIndex": "0" },
    }).to_string();
    let mut cfg_r = Config::load(&dir_r);
    cfg_r.deployment = dr.clone();
    cfg_r.save(&dir_r).unwrap();
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{r_claimer}"), "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374" } }));
    stand_in::answer("request_status", json!({ "state": "approved" }));
    stand_in::answer("propose_relayed_call", json!({ "request": "rel-i8-1", "state": "pending" }));

    let mut br = new_bridge(dir_r.clone());
    br.eth_override = Some(Box::new(U5CliEth { logs: r_logs, latest: base + 250, finalized: base + 200 }));
    br.relayed.rpc_override = Some(r_lez);
    // Pre-existing Round 28 relay_uncertain marker (no draw in positions.json yet):
    let cid = format!("rc-{}", &to_hex(&rc1)[..16]);
    let mut wst_r = br.wstate().unwrap();
    wst_r["relay_declared"] = json!({ "programs": [bridge_str, tp_str], "request": "decl-1" });
    wst_r["relay_uncertain"] = json!({ format!("propose:{cid}"): crate::retry::clock::now_ms() });
    br.put_wstate(&wst_r).unwrap();

    // Re-checking after restart + resending with after_uncertain must NOT start a new 1-48 h wait!
    let chk = br.relayed_check_now(&file_r);
    assert_eq!(chk["ok"], true, "{chk}");
    assert_eq!(chk["claim_early"], false, "must not start a new wait when R28 uncertain marker exists: {chk}");
    let rjob = br.relayed_claim_now(&cid, &json!({ "after_uncertain": true })).unwrap();
    assert_eq!(rjob["phase"], "approve", "resent relayed proposal must succeed without new 1-48h wait: {rjob}");

    let _ = std::fs::remove_dir_all(&dir_r);
}

#[test]
fn r34_item9_paused_cli_job_and_redeem_piece_release_lifecycle() {
    let start_s = 1_800_950_000u64;
    let clock = FakeClock::new(start_s * 1_000);

    // ── A. Paused CLI claim job is in-flight and MUST NOT be blocked by the privacy delay gate.
    let (dir, _capture, id1, _id2, _dep, eth, lez) = setup_cli_claim_world("r34-i9-paused");
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(eth));
    b.relayed.rpc_override = Some(lez);
    let st = crate::delay::ensure_deposit_claim_after(&b.store(), &id1, start_s).unwrap();
    assert!(st.waiting(start_s));
    assert!(b.store().deposit(&id1).unwrap()["claim_early"].is_null());

    // Without a paused job, real claim_with_mode is blocked by the privacy delay gate.
    let e_gate = b.claim_with_mode(&id1, &json!({}), false, None).unwrap_err();
    assert!(e_gate.contains("random privacy delay"), "{e_gate}");

    // Persist a paused CLI claim job for id1 (simulating an in-flight paused CLI job).
    let jdir = jobs::jobs_dir(&dir);
    std::fs::create_dir_all(&jdir).unwrap();
    std::fs::write(
        jdir.join("job-paused-1.json"),
        json!({
            "id": "job-paused-1",
            "kind": "claim",
            "subject": id1,
            "state": "paused",
            "step": 0,
            "steps": 1,
            "dry_run": false,
            "guarded": false,
            "prove_estimate_s": 0,
            "peak_estimate_mb": 0,
            "started": start_s * 1_000,
            "finished": null,
            "pid": std::process::id(),
            "error": null,
            "meta": {}
        })
        .to_string(),
    )
    .unwrap();
    // With the paused job present, claim_with_mode bypasses the privacy delay gate
    // (reaches the runner's busy check instead of refusing with "random privacy delay").
    let e_paused = b.claim_with_mode(&id1, &json!({}), false, None).unwrap_err();
    assert!(!e_paused.contains("random privacy delay"), "paused CLI job must not be blocked by privacy delay: {e_paused}");
    assert!(e_paused.to_ascii_lowercase().contains("busy") || e_paused.to_ascii_lowercase().contains("running") || e_paused.to_ascii_lowercase().contains("paused"), "{e_paused}");
    let _ = std::fs::remove_dir_all(&dir);

    // ── B. release() on a redeem piece: unknown releasable_at -> waiting -> confirmed override -> normal past ready_at.
    let dir_r = temp_dir("r34-i9-redeem");
    let d_r = config::builtin("bridge-test-network-v4").unwrap();
    let mut cfg = Config::load(&dir_r);
    cfg.deployment = d_r.clone();
    cfg.save(&dir_r).unwrap();
    let mut br = new_bridge(dir_r.clone());
    let rel_at = start_s + 3_600;
    let mut all = br.store().load().unwrap();
    all["redeems"] = json!([{
        "id": "red-i9",
        "symbol": "ETH",
        "eth_to": "0x4242424242424242424242424242424242424242",
        "exits_possible": true,
        "pieces": [
            { "denom_text": "0.01", "receive_text": "0.01", "relay_fee_text": "0", "relay_fee": "0", "from_kind": "private", "exit_commitment": "0x11", "burned": true },
            { "denom_text": "0.01", "receive_text": "0.01", "relay_fee_text": "0", "relay_fee": "0", "from_kind": "private", "exit_commitment": "0x22", "burned": true, "releasable_at": rel_at }
        ]
    }]);
    br.store().save(&all).unwrap();

    // Piece 0 has no releasable_at: returns release_unavailable without drawing.
    let r0_unk = ok(&br.release("red-i9-0".into(), "{}".into()));
    assert_eq!(r0_unk["available"], false, "{r0_unk}");
    assert!(r0_unk["what_happens_next"].as_str().unwrap_or("").contains("proved update"), "{r0_unk}");
    assert!(br.store().redeem("red-i9").unwrap()["pieces"][0].get("release_after").is_none());

    // Set releasable_at on piece 0 -> refused before ready_at, allowed with confirmed claim_early!
    let mut all2 = br.store().load().unwrap();
    all2["redeems"][0]["pieces"][0]["releasable_at"] = json!(rel_at);
    br.store().save(&all2).unwrap();
    assert!(err(&br.release("red-i9-0".into(), "{}".into())).contains("random privacy delay"));
    assert!(err(&br.release("red-i9-0".into(), json!({ "claim_early": true }).to_string())).contains("confirm_weaker"));
    let r0 = ok(&br.release("red-i9-0".into(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(r0["release_delay"]["override_recorded"], true, "{r0}");
    assert_eq!(r0["privacy"]["privacy_delay"]["status"], "overridden", "{r0}");
    assert_eq!(br.store().redeem("red-i9").unwrap()["pieces"][0]["claim_early"], true);

    // Piece 1: still waiting (override is per-piece!); advance FakeClock past release_after -> succeeds with {} and NO override!
    assert!(err(&br.release("red-i9-1".into(), "{}".into())).contains("random privacy delay"));
    let p1_after = br.store().redeem("red-i9").unwrap()["pieces"][1]["release_after"].as_u64().unwrap();
    clock.advance_s(p1_after.saturating_sub(crate::delay::now_s()) + 1);
    let r1 = ok(&br.release("red-i9-1".into(), "{}".into()));
    assert_eq!(r1["release_delay"]["waiting"], false, "{r1}");
    assert_eq!(r1["release_delay"]["override_recorded"], false, "{r1}");
    assert_eq!(r1["privacy"]["privacy_delay"]["status"], "on", "{r1}");
    assert!(br.store().redeem("red-i9").unwrap()["pieces"][1].get("claim_early").is_none());

    let _ = std::fs::remove_dir_all(&dir_r);
}

#[test]
fn r36_item1_sendback_zero_releasable_at_rereads_with_backoff_and_never_stores_zero() {
    stand_in::reset();
    let start_s = 1_800_900_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("r36-item1-zero-rel");
    let d = config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let recipient = [0x42u8; 20];
    let acct = lez::b58(&sha256(&[b"r36-i1-acct"]));
    let denom = 10_000_000_000_000_000u128;

    let k = sha256(&[b"r36-i1-k"]);
    let leaf = exit_leaf(&cfg_id, &[0; 20], denom, &wallet::exit_commitment(&k, &recipient, &[0; 20], denom, 0, &cfg_id));
    let root = merkle_root(&leaf, 0, &merkle_path(&[leaf], 0));
    let mut seal_bytes = [0x5au8; 260];
    seal_bytes[..4].copy_from_slice(&crate::withdraw::SELECTOR);
    let seal = hex0x(&seal_bytes);

    let mut cfg = Config::load(&dir);
    cfg.deployment = d.clone();
    cfg.save(&dir).unwrap();

    // Build a valid StateUpdated log for `leaf`.
    let mut log_data = Vec::new();
    log_data.extend([0u8; 32]);
    log_data.extend([1u8; 32]);
    log_data.extend(root);
    log_data.extend(eth::word_u64(0));
    log_data.extend(eth::word_u64(0xa0));
    log_data.extend(eth::word_u64(1));
    log_data.extend(leaf);
    let update_log = json!({
        "data": hex0x(&log_data),
        "blockNumber": format!("0x{:x}", d.vault_create_block + 50),
        "transactionHash": format!("0x{:064x}", d.vault_create_block + 50),
    });

    struct ZeroThenRealVault {
        replies: Arc<Mutex<Vec<u64>>>,
        reads: Arc<Mutex<usize>>,
        root: [u8; 32],
        log: Value,
        block_num: u64,
        ts: u64,
    }
    impl EthSource for ZeroThenRealVault {
        fn describe(&self) -> String { "r36-i1-vault".into() }
        fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if sel == &util::selector("releasableAt(address,bytes32)") {
                *self.reads.lock().unwrap() += 1;
                let mut q = self.replies.lock().unwrap();
                let v = if q.len() > 1 { q.remove(0) } else { q.first().copied().unwrap_or(0) };
                Ok(eth::word_u64(v).to_vec())
            } else if sel == &util::selector("releaseNullifierSpent(bytes32)") {
                Ok(eth::word_u64(0).to_vec())
            } else if sel == &util::selector("exitCount()") {
                Ok(eth::word_u64(1).to_vec())
            } else if sel == &util::selector("exitRoot()") {
                Ok(self.root.to_vec())
            } else if sel == &util::selector("updateGate()") {
                Ok(vec![])
            } else {
                Ok(vec![0u8; 32])
            }
        }
        fn block(&self, _: &str) -> Result<eth::BlockInfo, String> {
            Ok(eth::BlockInfo { number: self.block_num, hash: format!("0x{:064x}", self.block_num), timestamp: self.ts })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
        fn logs(&self, _: &[u8; 20], topic0: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
            if *topic0 == util::keccak(b"StateUpdated(bytes32,bytes32,bytes32,uint64,bytes32[])") {
                Ok(vec![self.log.clone()])
            } else {
                Ok(vec![])
            }
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let real_rel_at = start_s + 3_600;
    // Queue: first read returns 0 (unknown root), second returns real_rel_at, third returns 0 (lagging fallback must not clobber).
    let replies = Arc::new(Mutex::new(vec![0u64, real_rel_at, 0u64]));
    let reads = Arc::new(Mutex::new(0usize));

    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(HashMap::new()),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });

    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(ZeroThenRealVault {
        replies: replies.clone(),
        reads: reads.clone(),
        root,
        log: update_log,
        block_num: d.vault_create_block + 100,
        ts: start_s,
    }));
    b.relayed.rpc_override = Some(lez);

    let mut all = b.store().load().unwrap();
    all["send_backs"] = json!([{
        "id": "sb-zero-rel",
        "deployment": d.name,
        "vault": eth::addr_hex(&d.vault),
        "chain_id": d.chain_id,
        "eth_token": "0x0000000000000000000000000000000000000000",
        "symbol": "ETH",
        "decimals": 18,
        "denom_index": 0,
        "denom": denom.to_string(),
        "withdraw_fee": "0",
        "amount": denom.to_string(),
        "amount_text": "0.01 ETH",
        "account": format!("Public/{acct}"),
        "recipient": eth::addr_hex(&recipient),
        "key_index": 0,
        "max_relay_fee": "0",
        "exit_commitment": hex0x(&wallet::exit_commitment(&k, &recipient, &[0; 20], denom, 0, &cfg_id)),
        "exit_leaf": hex0x(&leaf),
        "release_nullifier": hex0x(&wallet::release_nullifier(&k)),
        "stage": "burned",
    }]);
    b.store().save(&all).unwrap();

    // 1. First poll: vault answers 0 for releasableAt.
    //    Must record root, NEVER store 0 as releasable_at, NOT draw release_after, back off, and say plainly vault has not seen root yet.
    let st1 = ok(&b.send_back_status("sb-zero-rel".into()));
    assert_eq!(*reads.lock().unwrap(), 1, "must read releasableAt once (not double-read in same poll)");
    assert_eq!(st1["stage"], "recorded", "{st1}");
    assert!(st1["root"].is_string(), "{st1}");
    assert!(st1["releasable_at"].is_null(), "must never expose 0 as releasable_at: {st1}");
    assert!(st1["release_after"].is_null(), "must not draw while releasable_at is unknown: {st1}");
    assert_eq!(st1["busy"], true, "unknown root should back off: {st1}");
    let note1 = st1["note"].as_str().unwrap_or("");
    assert!(
        note1.to_ascii_lowercase().contains("vault") && note1.to_ascii_lowercase().contains("root"),
        "note should say plainly the vault has not seen the root yet: {st1}"
    );
    assert!(st1["wait"]["seconds"].is_null(), "wait.seconds must be null (not 0) while root unknown: {st1}");
    let stored1 = b.sb_get_pub("sb-zero-rel").unwrap();
    assert!(stored1["releasable_at"].is_null(), "must NEVER store 0 on disk: {stored1}");
    assert!(stored1["release_after"].is_null(), "{stored1}");

    // 2. Immediate second poll within backoff: does not hammer Ethereum, still explains vault has not seen root yet.
    let st_bo = ok(&b.send_back_status("sb-zero-rel".into()));
    assert_eq!(*reads.lock().unwrap(), 1, "backoff must prevent immediate re-read");
    assert_eq!(st_bo["busy"], true, "{st_bo}");
    assert!(
        st_bo["note"].as_str().unwrap_or("").to_ascii_lowercase().contains("root"),
        "backed-off note should still explain vault has not seen root yet: {st_bo}"
    );

    // 3. While releasable_at is unknown, release(), release_code, and settle refuse plainly (saying vault hasn't seen root) and do not draw.
    let e_rel = err(&b.release("sb-zero-rel".into(), "{}".into()));
    assert!(e_rel.to_ascii_lowercase().contains("root"), "{e_rel}");
    let mut sb_sealed = b.sb_get_pub("sb-zero-rel").unwrap();
    sb_sealed["seal"] = json!(seal);
    b.sb_put_pub(&sb_sealed).unwrap();
    let e_rc = err(&b.send_back_release_code("sb-zero-rel".into()));
    assert!(e_rc.to_ascii_lowercase().contains("root"), "{e_rc}");
    let e_settle = err(&b.send_back_settle("sb-zero-rel".into(), r#"{}"#.into()));
    assert!(e_settle.to_ascii_lowercase().contains("root"), "{e_settle}");
    assert!(b.sb_get_pub("sb-zero-rel").unwrap()["release_after"].is_null(), "no draw on unknown root");

    // 4. Advance past backoff (2 s initial -> +5 s): re-reads releasableAt, gets real_rel_at, stores it, and draws release_after!
    clock.advance_s(5);
    let st2 = ok(&b.send_back_status("sb-zero-rel".into()));
    assert_eq!(*reads.lock().unwrap(), 2, "must re-read releasableAt once backoff expires");
    assert_eq!(st2["releasable_at"], real_rel_at, "{st2}");
    let rel_after = st2["release_after"].as_u64().expect("must draw once real releasable_at is known");
    let delay_s = b.sb_get_pub("sb-zero-rel").unwrap()["release_delay_s"].as_u64().unwrap();
    assert_eq!(rel_after, real_rel_at + delay_s, "{st2}");
    assert!(st2.get("busy").is_none() || st2["busy"] != true, "{st2}");
    assert!(st2["note"].is_null(), "{st2}");

    // 5. Lagging node returns 0 on a subsequent re-read while now < real_rel_at: must NOT clobber the known real_rel_at!
    let st3 = ok(&b.send_back_status("sb-zero-rel".into()));
    assert_eq!(*reads.lock().unwrap(), 3);
    assert_eq!(st3["releasable_at"], real_rel_at, "lagging 0 must not overwrite known releasable_at: {st3}");
    assert_eq!(st3["release_after"], rel_after, "{st3}");

    // 6. Legacy record on disk with stored `releasable_at: 0`: treated as unknown in view and re-read on status!
    *replies.lock().unwrap() = vec![real_rel_at];
    let mut leg = b.sb_get_pub("sb-zero-rel").unwrap();
    leg["releasable_at"] = json!(0);
    leg["release_after"] = Value::Null;
    leg["release_delay_s"] = Value::Null;
    leg["release_base"] = Value::Null;
    b.sb_put_pub(&leg).unwrap();
    let list = ok(&b.send_backs());
    assert!(list["send_backs"][0]["releasable_at"].is_null(), "stored 0 must be treated as unknown: {list}");
    let st4 = ok(&b.send_back_status("sb-zero-rel".into()));
    assert_eq!(st4["releasable_at"], real_rel_at, "legacy 0 must be re-read and repaired: {st4}");
    assert!(st4["release_after"].as_u64().is_some(), "{st4}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r36_item2_burned_redeem_piece_returns_release_unavailable_until_root_known_then_enforces_delay() {
    stand_in::reset();
    let start_s = 1_800_950_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("r36-item2-redeem-piece");
    let d = config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let recipient = [0x42u8; 20];
    let denom = 10_000_000_000_000_000u128;

    let k = sha256(&[b"r36-i2-k"]);
    let e_commit = wallet::exit_commitment(&k, &recipient, &[0; 20], denom, 0, &cfg_id);
    let leaf = exit_leaf(&cfg_id, &[0; 20], denom, &e_commit);
    let root = merkle_root(&leaf, 0, &merkle_path(&[leaf], 0));

    let mut cfg = Config::load(&dir);
    cfg.deployment = d.clone();
    cfg.save(&dir).unwrap();

    let mut log_data = Vec::new();
    log_data.extend([0u8; 32]);
    log_data.extend([1u8; 32]);
    log_data.extend(root);
    log_data.extend(eth::word_u64(0));
    log_data.extend(eth::word_u64(0xa0));
    log_data.extend(eth::word_u64(1));
    log_data.extend(leaf);
    let update_log = json!({
        "data": hex0x(&log_data),
        "blockNumber": format!("0x{:x}", d.vault_create_block + 50),
        "transactionHash": format!("0x{:064x}", d.vault_create_block + 50),
    });

    struct RedeemVaultState {
        has_update: bool,
        releasable_at: u64,
    }
    struct RedeemVault {
        state: Arc<Mutex<RedeemVaultState>>,
        root: [u8; 32],
        log: Value,
        block_num: u64,
        ts: u64,
    }
    impl EthSource for RedeemVault {
        fn describe(&self) -> String { "r36-i2-vault".into() }
        fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let st = self.state.lock().unwrap();
            let sel = &data[..4];
            if sel == &util::selector("releasableAt(address,bytes32)") {
                Ok(eth::word_u64(st.releasable_at).to_vec())
            } else if sel == &util::selector("exitCount()") {
                Ok(eth::word_u64(u64::from(st.has_update)).to_vec())
            } else if sel == &util::selector("exitRoot()") {
                let r = if st.has_update { self.root } else { crate::relayed::zero_hashes()[32] };
                Ok(r.to_vec())
            } else if sel == &util::selector("updateGate()") {
                Ok(vec![])
            } else {
                Ok(vec![0u8; 32])
            }
        }
        fn block(&self, _: &str) -> Result<eth::BlockInfo, String> {
            Ok(eth::BlockInfo { number: self.block_num, hash: format!("0x{:064x}", self.block_num), timestamp: self.ts })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
        fn logs(&self, _: &[u8; 20], topic0: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
            if self.state.lock().unwrap().has_update
                && *topic0 == util::keccak(b"StateUpdated(bytes32,bytes32,bytes32,uint64,bytes32[])")
            {
                Ok(vec![self.log.clone()])
            } else {
                Ok(vec![])
            }
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let vstate = Arc::new(Mutex::new(RedeemVaultState { has_update: false, releasable_at: 0 }));
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(RedeemVault {
        state: vstate.clone(),
        root,
        log: update_log,
        block_num: d.vault_create_block + 100,
        ts: start_s,
    }));

    let mut all = b.store().load().unwrap();
    all["redeems"] = json!([{
        "id": "red-i2",
        "symbol": "ETH",
        "eth_token": "0x0000000000000000000000000000000000000000",
        "eth_to": eth::addr_hex(&recipient),
        "exits_possible": true,
        "pieces": [{
            "denom": denom.to_string(),
            "denom_text": "0.01",
            "receive_text": "0.01",
            "relay_fee_text": "0",
            "relay_fee": "0",
            "from_kind": "private",
            "exit_commitment": hex0x(&e_commit),
            "burned": true
        }]
    }]);
    b.store().save(&all).unwrap();

    // 1. Before any exit root exists on Ethereum: release() MUST return release_unavailable (not an endless error!), and draw nothing.
    let rel1 = ok(&b.release("red-i2-0".into(), "{}".into()));
    assert_eq!(rel1["available"], false, "{rel1}");
    assert_eq!(rel1["reason"], d.release_note.as_str(), "should show vault release_unavailable explanation: {rel1}");
    assert!(rel1["what_happens_next"].as_str().unwrap_or("").contains("proved update"), "{rel1}");
    assert!(rel1.get("release_after").is_none(), "{rel1}");
    assert!(b.store().redeem("red-i2").unwrap()["pieces"][0].get("release_after").is_none());

    // 2. Exit root appears in StateUpdated, but vault still answers 0 for releasableAt:
    //    still returns release_unavailable, never stores 0, never draws.
    vstate.lock().unwrap().has_update = true;
    let rel2 = ok(&b.release("red-i2-0".into(), "{}".into()));
    assert_eq!(rel2["available"], false, "{rel2}");
    assert_eq!(rel2["reason"], d.release_note.as_str(), "{rel2}");
    let p_zero = b.store().redeem("red-i2").unwrap()["pieces"][0].clone();
    assert!(p_zero["releasable_at"].is_null(), "must never store 0: {p_zero}");
    assert!(p_zero["release_after"].is_null(), "must not draw while releasableAt == 0: {p_zero}");

    // 3. Vault now knows releasableAt = start_s + 3600: piece learns its time from its exit root and enforces the send-back delay rule!
    let vault_rel_at = start_s + 3_600;
    vstate.lock().unwrap().releasable_at = vault_rel_at;
    let e_wait = err(&b.release("red-i2-0".into(), "{}".into()));
    assert!(e_wait.contains("random privacy delay"), "{e_wait}");
    let p_known = b.store().redeem("red-i2").unwrap()["pieces"][0].clone();
    assert_eq!(p_known["releasable_at"], vault_rel_at, "{p_known}");
    let rel_after = p_known["release_after"].as_u64().expect("drawn once root time learned");
    let delay_s = p_known["release_delay_s"].as_u64().unwrap();
    assert_eq!(rel_after, vault_rel_at + delay_s);

    // 4. If the vault lowers releasableAt before it passes, exits() re-reads and shifts with the same offset.
    let lowered_rel_at = start_s + 1_800;
    vstate.lock().unwrap().releasable_at = lowered_rel_at;
    let ex = ok(&b.exits());
    assert_eq!(ex["exits"][0]["release_after"], lowered_rel_at + delay_s, "{ex}");

    // 5. Advance past release_after -> release() succeeds with release_unavailable + release_delay (waiting: false, no override).
    clock.advance_s((lowered_rel_at + delay_s).saturating_sub(crate::delay::now_s()) + 1);
    let rel3 = ok(&b.release("red-i2-0".into(), "{}".into()));
    assert_eq!(rel3["available"], false, "{rel3}");
    assert_eq!(rel3["reason"], d.release_note.as_str(), "{rel3}");
    assert_eq!(rel3["release_delay"]["waiting"], false, "{rel3}");
    assert_eq!(rel3["release_delay"]["override_recorded"], false, "{rel3}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r36_items3_4_receive_status_shows_only_wait_and_all_apis_use_waiting_stage() {
    stand_in::reset();
    let start_s = 1_800_980_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("r36-items3-4-wait-stage");
    let mut d = config::builtin("bridge-test-network-v5").unwrap();
    d.attest_program = d.bridge_program.clone();
    d.attest_instance = "inst-r36".into();
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let mut cfg = Config::load(&dir);
    cfg.deployment = d.clone();
    cfg.save(&dir).unwrap();

    let recipient = sha256(&[b"r36-i34-priv"]);
    let acct = lez::b58(&recipient);
    let k = sha256(&[b"r36-i34-k"]);
    let denom = 10_000_000_000_000_000u128;
    let tok = [0u8; 20];
    let commit = wallet::deposit_commitment(&k, &recipient, &tok, denom, &cfg_id);
    let nf = crate::relayed::claim_nullifier(&k, &recipient, &tok, denom);

    // Build a Deposit log at block vault_create_block + 50 (finalized, under light-client anchor).
    let dep_block = d.vault_create_block + 50;
    let mut log_data = Vec::new();
    log_data.extend(eth::word_u64(0)); // denom_index
    log_data.extend(commit);
    log_data.extend(eth::word_u64(0)); // leaf_index
    log_data.extend(commit); // root
    let dep_log = json!({
        "topics": [
            hex0x(&util::keccak(b"Deposited(address,uint32,bytes32,uint256,bytes32)")),
            hex0x(&eth::word_address(&tok)),
        ],
        "data": hex0x(&log_data),
        "blockNumber": format!("0x{:x}", dep_block),
        "transactionHash": format!("0x{:064x}", dep_block),
    });

    let anchor_hash = sha256(&[b"r36-i34-anchor-hash"]);
    let anchor_block = dep_block + 20;

    struct I34Eth {
        log: Value,
        dep_block: u64,
        anchor_block: u64,
        anchor_hash: [u8; 32],
        ts: u64,
    }
    impl EthSource for I34Eth {
        fn describe(&self) -> String { "r36-i34-eth".into() }
        fn call(&self, _: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            let sel = &data[..4];
            if sel == &util::selector("depositCount()") {
                Ok(eth::word_u64(1).to_vec())
            } else {
                Ok(vec![0u8; 32])
            }
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let n = if tag == "latest" {
                self.anchor_block + 50
            } else if tag == "finalized" {
                self.anchor_block + 10
            } else if let Some(h) = tag.strip_prefix("0x") {
                u64::from_str_radix(h, 16).unwrap_or(self.dep_block)
            } else {
                self.dep_block
            };
            Ok(eth::BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: self.ts })
        }
        fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
            if hash.eq_ignore_ascii_case(&hex0x(&self.anchor_hash)) {
                Ok(Some(eth::BlockInfo { number: self.anchor_block, hash: hex0x(&self.anchor_hash), timestamp: self.ts }))
            } else {
                Ok(None)
            }
        }
        fn logs(&self, _: &[u8; 20], _: &[u8; 32], _: u64, _: u64) -> Result<Vec<Value>, String> {
            Ok(vec![self.log.clone()])
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    let mut accts = HashMap::new();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let cfg_pda = lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED));
    accts.insert(
        cfg_pda,
        json!({ "data": { "actor_states": { d.bridge_program.clone(): bytes_json(&relayed_config_bytes(&d)) } } }),
    );

    // Part A (Item 3): receive_status / receives / receive_request during privacy wait show ONLY the wait text,
    // never both "Waiting (privacy), ready at ..." and "Arrived: ... is ready to claim".
    let d4 = config::builtin("bridge-test-network-v4").unwrap();
    let cfg_id4 = util::hex32(&d4.cfg_id).unwrap();
    let commit4 = wallet::deposit_commitment(&k, &recipient, &tok, denom, &cfg_id4);
    let mut log_data4 = Vec::new();
    log_data4.extend(eth::word_u64(0));
    log_data4.extend(commit4);
    log_data4.extend(eth::word_u64(0));
    log_data4.extend(commit4);
    let dep_block4 = d4.vault_create_block + 50;
    let dep_log4 = json!({
        "topics": [
            hex0x(&util::keccak(b"Deposited(address,uint32,bytes32,uint256,bytes32)")),
            hex0x(&eth::word_address(&tok)),
        ],
        "data": hex0x(&log_data4),
        "blockNumber": format!("0x{:x}", dep_block4),
        "transactionHash": format!("0x{:064x}", dep_block4),
    });
    let bridge4 = util::lez_account(&d4.bridge_program).unwrap();
    let mut accts4 = HashMap::new();
    accts4.insert(
        lez::b58(&lez::pda(&bridge4, &lez::CONFIG_SEED)),
        json!({ "data": { "actor_states": { d4.bridge_program.clone(): bytes_json(&relayed_config_bytes(&d4)) } } }),
    );
    accts4.insert(
        lez::b58(&lez::pda(&bridge4, &lez::root_seed(&commit4))),
        json!({ "data": { "actor_states": { d4.bridge_program.clone(): [1] } } }),
    );

    let mut cfg4 = Config::load(&dir);
    cfg4.deployment = d4.clone();
    cfg4.save(&dir).unwrap();
    let mut b4 = new_bridge(dir.clone());
    b4.eth_override = Some(Box::new(I34Eth {
        log: dep_log4,
        dep_block: dep_block4,
        anchor_block: dep_block4 + 20,
        anchor_hash,
        ts: start_s,
    }));
    b4.relayed.rpc_override = Some(Arc::new(U5Lez {
        accounts: Mutex::new(accts4),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    }));
    let req_code = crate::request::encode(d4.chain_id, &d4.vault, &tok, 0, denom, &commit4).unwrap();
    let dep_id4 = "dep-r36-i3";
    b4.store()
        .put_deposit(json!({
            "id": dep_id4,
            "derivation": "names-app",
            "account": acct,
            "account_kind": "public",
            "symbol": "ETH",
            "eth_token": eth::addr_hex(&tok),
            "denom": denom.to_string(),
            "denom_index": 0,
            "commitment": hex0x(&commit4),
            "nullifier": hex0x(&nf),
            "deployment": d4.name,
            "vault": eth::addr_hex(&d4.vault),
            "chain_id": d4.chain_id,
            "request": req_code,
            "created": start_s * 1_000,
        }))
        .unwrap();

    let st_wait = ok(&b4.receive_status(dep_id4.into()));
    assert_eq!(st_wait["stage"], "waiting", "{st_wait}");
    let txt_wait = st_wait["text"].as_str().unwrap();
    assert!(txt_wait.contains("Waiting (privacy), ready at"), "{txt_wait}");
    assert!(!txt_wait.contains("Arrived:"), "must show ONLY the wait during privacy delay, not Arrived: {txt_wait}");
    assert!(!txt_wait.contains("ready to claim"), "must not say ready to claim while waiting: {txt_wait}");

    let list_wait = ok(&b4.receives());
    let row_wait = &list_wait["receives"][0];
    assert_eq!(row_wait["stage"], "waiting", "{row_wait}");
    let ltxt = row_wait["text"].as_str().unwrap();
    assert!(ltxt.contains("Waiting (privacy), ready at") && !ltxt.contains("Arrived:") && !ltxt.contains("ready to claim"), "{ltxt}");

    let req_wait = ok(&b4.receive_request(dep_id4.into()));
    assert_eq!(req_wait["stage"], "waiting", "{req_wait}");
    let rtxt = req_wait["text"].as_str().unwrap();
    assert!(rtxt.contains("Waiting (privacy), ready at") && !rtxt.contains("Arrived:") && !rtxt.contains("ready to claim"), "{rtxt}");

    // Advance past claim_after -> transitions to "claimable" and shows "Arrived: ... is ready to claim"!
    let ready_at = st_wait["claim_after"].as_u64().unwrap();
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    let list_ready = ok(&b4.receives());
    assert_eq!(list_ready["receives"][0]["stage"], "claimable", "{list_ready}");
    assert!(list_ready["receives"][0]["text"].as_str().unwrap().contains("Arrived: 0.01 ETH is ready to claim"), "{list_ready}");

    // Part B (Item 4): deposits() uses stage "waiting" (same as receives/receive_status), never "anchored"!
    let dir5 = temp_dir("r36-item4-deposits-stage");
    let mut cfg5 = Config::load(&dir5);
    cfg5.deployment = d.clone();
    cfg5.save(&dir5).unwrap();
    let mut b5 = new_bridge(dir5.clone());
    b5.cfg.deployment = d.clone();
    b5.eth_override = Some(Box::new(I34Eth {
        log: dep_log,
        dep_block,
        anchor_block,
        anchor_hash,
        ts: start_s,
    }));
    b5.relayed.rpc_override = Some(Arc::new(U5Lez {
        accounts: Mutex::new(accts),
        channel: "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374".into(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    }));
    b5.registry_cache = Some((
        now_ms(),
        json!({
            "attestation": { "anchor_block": anchor_block, "anchor_recorded": true },
            "vault": { "exits_possible": true }
        }),
    ));
    b5.store()
        .put_deposit(json!({
            "id": "dep-r36-i4",
            "derivation": "names-app",
            "account": acct,
            "account_kind": "private",
            "symbol": "ETH",
            "eth_token": eth::addr_hex(&tok),
            "denom": denom.to_string(),
            "denom_index": 0,
            "commitment": hex0x(&commit),
            "nullifier": hex0x(&nf),
            "deployment": d.name,
            "vault": eth::addr_hex(&d.vault),
            "chain_id": d.chain_id,
            "created": crate::delay::now_s() * 1_000,
        }))
        .unwrap();
    let deps_w = ok(&b5.deposits());
    assert_eq!(deps_w["deposits"][0]["stage"], "waiting", "deposits() must use stage 'waiting', not 'anchored': {deps_w}");
    assert!(deps_w["deposits"][0]["stage_text"].as_str().unwrap().contains("Waiting random privacy delay"), "{deps_w}");
    let ready5 = deps_w["deposits"][0]["claim_after"].as_u64().unwrap();
    clock.advance_s(ready5.saturating_sub(crate::delay::now_s()) + 1);
    let deps_c = ok(&b5.deposits());
    assert_eq!(deps_c["deposits"][0]["stage"], "claimable", "{deps_c}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir5);
}

#[test]
fn r36_item5_names_claim_gate_runs_before_wallet_secret_and_cli_emit() {
    stand_in::reset();
    let start_s = 1_801_000_000u64;
    let clock = FakeClock::new(start_s * 1_000);
    let dir = temp_dir("r36-item5-names-gate");
    let dep = Deployment::from_json(&serde_json::from_str::<Value>(V8_FIXTURE).unwrap()).unwrap();
    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let tok = &dep.tokens[1]; // dUSDC
    let denom = tok.denoms[0];
    let cfg_id = util::hex32(&dep.cfg_id).unwrap();

    let s_ready = sha256(&[b"r36-i5-ready"]);
    let s_unanch = sha256(&[b"r36-i5-unanch"]);
    let c_ready = attested::commitment(&s_ready, &claimer, &tok.eth_token, denom, &cfg_id);
    let c_unanch = attested::commitment(&s_unanch, &claimer, &tok.eth_token, denom, &cfg_id);
    let l_ready = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c_ready);
    let l_unanch = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &c_unanch);
    let r_ready = merkle_root(&l_ready, 0, &merkle_path(&[l_ready], 0));
    let r_unanch = merkle_root(&l_unanch, 1, &merkle_path(&[l_ready, l_unanch], 1));
    let slot = attested::deposit_root_slot_key(&r_ready, 83);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&dep.vault, &slot, 1);

    let mut header_json = json!({
        "parentHash": format!("0x{}", "11".repeat(32)),
        "sha3Uncles": "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
        "miner": "0x8f614cdb61e37b6f18d9705942c93fa86b04d711",
        "stateRoot": hex0x(&state_root),
        "transactionsRoot": format!("0x{}", "33".repeat(32)),
        "receiptsRoot": format!("0x{}", "44".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0", "number": format!("0x{:x}", 12_200_200u64), "gasLimit": "0x1c9c380",
        "gasUsed": "0x5208", "timestamp": "0x6b2bc4d4", "extraData": "0x73796e746865746963",
        "mixHash": format!("0x{}", "55".repeat(32)), "nonce": "0x0000000000000000", "baseFeePerGas": "0x27",
        "withdrawalsRoot": format!("0x{}", "66".repeat(32)), "blobGasUsed": "0x0", "excessBlobGas": "0x0",
        "parentBeaconBlockRoot": format!("0x{}", "77".repeat(32)),
        "requestsHash": "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    let anchor_hash = util::keccak(&attested::encode_header_rlp(&header_json).unwrap());
    header_json["hash"] = json!(hex0x(&anchor_hash));

    // Deposit 0 is under anchor (block 12_200_100 <= 12_200_200); deposit 1 is NOT anchored yet (12_200_250 > 12_200_200).
    let deposit_logs = vec![
        cli_deposit_log(&tok.eth_token, &c_ready, 0, &r_ready, 12_200_100),
        cli_deposit_log(&tok.eth_token, &c_unanch, 1, &r_unanch, 12_200_250),
    ];

    let bp = util::lez_account(&dep.bridge_program).unwrap();
    let ap = util::lez_account(&dep.attest_program).unwrap();
    let ai = util::hex32(&dep.attest_instance).unwrap();
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    for b in [0x11u8, 0x22, 0x33, 0x44] { store_bytes.extend_from_slice(&[b; 32]); }
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0); store_bytes.push(0);
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());

    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&dep.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);

    let mut accounts = HashMap::new();
    accounts.insert(
        lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        json!({ "nonce": 0, "data": { "actor_states": { dep.bridge_program.clone(): bytes_json(&encode_v8_config(&dep)), lez::NATIVE: bytes_json(&100_000_000u128.to_le_bytes()) } } }),
    );
    accounts.insert(lez::b58(&lez::attest_store_pda(&ap, &ai)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&store_bytes) } } }));
    accounts.insert(lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)), json!({ "nonce": 0, "data": { "actor_states": { dep.attest_program.clone(): bytes_json(&anchor_bytes) } } }));

    let lez = Arc::new(U5Lez {
        accounts: Mutex::new(accounts),
        channel: dep.bridge["lez_chain_id"].as_str().unwrap().trim_start_matches("0x").to_owned(),
        calls: Mutex::new(vec![]),
        relay_replies: Mutex::new(vec![]),
        settle_replies: Mutex::new(vec![]),
    });

    let install_wallet_answers = |secret: [u8; 32]| {
        stand_in::reset();
        stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Private/{claimer_str}"), "account_kind": "private" }] }));
        stand_in::answer("token_sources", json!([{ "token_program": dep.token_program }]));
        stand_in::answer("app_secret", json!({ "granted": true, "first": 0, "values": [hex0x(&secret)] }));
        stand_in::answer("propose_private_call", json!({ "request": "req-r36-i5", "state": "pending", "check": "ready" }));
        stand_in::answer("request_status", json!({ "request": "req-r36-i5", "state": "running", "phase": "prove" }));
    };

    // ── A. Native Names claim path: gate must refuse BEFORE asking wallet for secret or access!
    install_wallet_answers(s_ready);
    let mut b = new_bridge(dir.clone());
    b.eth_override = Some(Box::new(U5NamesEth {
        chain_id: dep.chain_id,
        deposit_logs: deposit_logs.clone(),
        header_json: header_json.clone(),
        proof_json: proof_json.clone(),
        latest: 12_200_350,
        finalized: 12_200_300,
    }));
    b.relayed.rpc_override = Some(lez.clone());
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));

    let id_ready = "dep-r36-i5-ready";
    let id_unanch = "dep-r36-i5-unanch";
    let nf_ready = attested::nullifier(&s_ready, &claimer, &tok.eth_token, denom);
    let nf_unanch = attested::nullifier(&s_unanch, &claimer, &tok.eth_token, denom);
    b.store().put_deposit(json!({
        "id": id_ready, "derivation": "names-app", "key_index": 0,
        "account": claimer_str, "account_kind": "private",
        "symbol": "dUSDC", "eth_token": eth::addr_hex(&tok.eth_token),
        "denom": denom.to_string(), "denom_index": 0,
        "commitment": hex0x(&c_ready), "nullifier": hex0x(&nf_ready),
        "deployment": dep.name, "vault": eth::addr_hex(&dep.vault), "chain_id": dep.chain_id,
        "created": start_s * 1_000,
    })).unwrap();
    b.store().put_deposit(json!({
        "id": id_unanch, "derivation": "names-app", "key_index": 1,
        "account": claimer_str, "account_kind": "private",
        "symbol": "dUSDC", "eth_token": eth::addr_hex(&tok.eth_token),
        "denom": denom.to_string(), "denom_index": 0,
        "commitment": hex0x(&c_unanch), "nullifier": hex0x(&nf_unanch),
        "deployment": dep.name, "vault": eth::addr_hex(&dep.vault), "chain_id": dep.chain_id,
        "created": start_s * 1_000,
    })).unwrap();

    // 1. Unanchored deposit: fails without drawing AND without asking wallet!
    let e_unanch = err(&b.claim(id_unanch.into(), "{}".into()));
    assert!(e_unanch.contains("newer than the attestation's latest anchor"), "{e_unanch}");
    assert!(b.store().deposit(id_unanch).unwrap()["claim_after"].is_null(), "must not draw before ready");
    assert_eq!(stand_in::count("app_secret"), 0, "must not ask wallet for secret on unanchored deposit");
    assert_eq!(stand_in::count("granted_accounts"), 0);

    // 2. Anchored deposit waiting its privacy delay: draws once, refuses for the wait, and NEVER asks wallet!
    let e_wait = err(&b.claim(id_ready.into(), "{}".into()));
    assert!(e_wait.contains("random privacy delay"), "{e_wait}");
    assert!(b.store().deposit(id_ready).unwrap()["claim_after"].as_u64().is_some(), "should draw once material is ready");
    assert_eq!(stand_in::count("app_secret"), 0, "native gate must refuse BEFORE asking wallet for app_secret");
    assert_eq!(stand_in::count("granted_accounts"), 0, "native gate must refuse BEFORE wallet_gate");
    assert_eq!(stand_in::count("propose_private_call"), 0);

    // 3. Once the privacy wait passes: wallet IS asked and claim succeeds!
    let ready_at = b.store().deposit(id_ready).unwrap()["claim_after"].as_u64().unwrap();
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    let job_native = ok(&b.claim(id_ready.into(), "{}".into()));
    assert_eq!(job_native["state"], "running", "{job_native}");
    assert!(stand_in::count("app_secret") >= 1, "should ask wallet for secret once gate passes");
    assert_eq!(stand_in::count("propose_private_call"), 1);

    // ── B. CLI Names claim path: gate must refuse BEFORE asking wallet OR running CLI --emit-call!
    let dir_cli = temp_dir("r36-item5-names-cli-gate");
    let cli_log = dir_cli.join("cli.log");
    let fake_cli = dir_cli.join("fake-lez-bridge");
    let fake_wallet = dir_cli.join("wallet");
    std::fs::create_dir_all(&fake_wallet).unwrap();
    std::fs::write(fake_wallet.join("storage.json"), "{}").unwrap();
    let anchor_hex = hex0x(&anchor_hash);
    let root_hex = hex0x(&r_ready);
    let script = format!(
        "#!/bin/sh\necho \"$@\" >> \"{}\"\ncase \"$*\" in\n  *\"--help\"*)\n    echo \"--json --emit-call\"\n    exit 0\n    ;;\n  *\"attest show\"*)\n    echo '{{\"latest_anchor\":{{\"value\":\"{}\",\"recorded\":true}},\"finalized_slot\":11858080,\"updates\":180}}'\n    exit 0\n    ;;\n  *\"claim-attested\"*)\n    out=\"\"\n    while [ $# -gt 0 ]; do\n      if [ \"$1\" = \"--emit-call\" ]; then out=\"$2\"; shift; fi\n      shift\n    done\n    printf '%s' '{{\"programs\":[\"{}\"],\"accounts\":[],\"message\":\"00\",\"openings\":[],\"fee_payer\":\"wallet\",\"declared\":{{\"max_fee\":\"0\",\"debits\":[]}}}}' > \"$out\"\n    echo '{{\"event\":\"plan\",\"root\":\"{}\"}}'\n    echo '{{\"event\":\"result\",\"ok\":true,\"recipient\":\"{}\",\"recipient_kind\":\"one_time\",\"sponsored\":true,\"sponsor\":\"0\",\"root\":\"{}\",\"message_bytes\":100}}'\n    exit 0\n    ;;\nesac\nexit 1\n",
        cli_log.display(),
        anchor_hex,
        dep.bridge_program,
        root_hex,
        claimer_str,
        root_hex,
    );
    std::fs::write(&fake_cli, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_cli).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_cli, perms).unwrap();
    }

    install_wallet_answers(s_ready);
    let mut b_cli = new_bridge(dir_cli.clone());
    b_cli.eth_override = Some(Box::new(U5NamesEth {
        chain_id: dep.chain_id,
        deposit_logs: deposit_logs.clone(),
        header_json: header_json.clone(),
        proof_json: proof_json.clone(),
        latest: 12_200_350,
        finalized: 12_200_300,
    }));
    b_cli.relayed.rpc_override = Some(lez.clone());
    ok(&b_cli.use_deployment(V8_FIXTURE.to_owned()));
    ok(&b_cli.set_cli(fake_cli.display().to_string(), fake_wallet.display().to_string()));
    b_cli.registry_cache = Some((
        now_ms(),
        json!({
            "attestation": { "anchor": anchor_hex, "anchor_block": 12_200_200, "anchor_recorded": true },
            "tokens": [{ "eth_token": eth::addr_hex(&tok.eth_token), "denoms": [{ "value": denom.to_string() }] }],
            "vault": { "exits_possible": true }
        }),
    ));
    // Place pre-fetched material so claim_material doesn't shell out to fetch_material.
    let mat_dir = dir_cli.join("material").join(format!("{}-{}", &anchor_hex[2..14], &root_hex[2..14]));
    std::fs::create_dir_all(&mat_dir).unwrap();
    std::fs::write(mat_dir.join("eth_getProof.json"), proof_json.to_string()).unwrap();
    std::fs::write(mat_dir.join("header.rlp.hex"), hex0x(&attested::encode_header_rlp(&header_json).unwrap())).unwrap();

    b_cli.store().put_deposit(json!({
        "id": id_ready, "derivation": "names-app", "key_index": 0,
        "account": claimer_str, "account_kind": "private",
        "symbol": "dUSDC", "eth_token": eth::addr_hex(&tok.eth_token),
        "denom": denom.to_string(), "denom_index": 0,
        "commitment": hex0x(&c_ready), "nullifier": hex0x(&nf_ready),
        "deployment": dep.name, "vault": eth::addr_hex(&dep.vault), "chain_id": dep.chain_id,
        "created": crate::delay::now_s() * 1_000,
    })).unwrap();
    b_cli.store().put_deposit(json!({
        "id": id_unanch, "derivation": "names-app", "key_index": 1,
        "account": claimer_str, "account_kind": "private",
        "symbol": "dUSDC", "eth_token": eth::addr_hex(&tok.eth_token),
        "denom": denom.to_string(), "denom_index": 0,
        "commitment": hex0x(&c_unanch), "nullifier": hex0x(&nf_unanch),
        "deployment": dep.name, "vault": eth::addr_hex(&dep.vault), "chain_id": dep.chain_id,
        "created": crate::delay::now_s() * 1_000,
    })).unwrap();

    // Clear CLI log after set_cli's --help check.
    let _ = std::fs::write(&cli_log, "");

    // 1. CLI unanchored: no draw, no wallet call, no --emit-call!
    let e_cli_unanch = err(&b_cli.claim(id_unanch.into(), "{}".into()));
    assert!(e_cli_unanch.contains("newer than the attestation's latest anchor"), "{e_cli_unanch}");
    assert!(b_cli.store().deposit(id_unanch).unwrap()["claim_after"].is_null());
    assert_eq!(stand_in::count("app_secret"), 0);
    assert!(!std::fs::read_to_string(&cli_log).unwrap_or_default().contains("claim-attested"));

    // 2. CLI waiting privacy delay: draws once, refuses BEFORE asking wallet AND BEFORE running CLI --emit-call!
    let e_cli_wait = err(&b_cli.claim(id_ready.into(), "{}".into()));
    assert!(e_cli_wait.contains("random privacy delay"), "{e_cli_wait}");
    assert!(b_cli.store().deposit(id_ready).unwrap()["claim_after"].as_u64().is_some());
    assert_eq!(stand_in::count("app_secret"), 0, "CLI Names gate must refuse BEFORE asking wallet for app_secret");
    assert_eq!(stand_in::count("granted_accounts"), 0, "CLI Names gate must refuse BEFORE wallet_gate");
    let log_before = std::fs::read_to_string(&cli_log).unwrap_or_default();
    assert!(!log_before.contains("claim-attested"), "CLI Names gate must refuse BEFORE running CLI emit:\n{log_before}");

    // 3. With confirmed claim_early: now asks wallet, runs CLI --emit-call, records override, and proposes!
    let job_cli = ok(&b_cli.claim(id_ready.into(), json!({ "claim_early": true, "confirm_weaker": true }).to_string()));
    assert_eq!(job_cli["state"], "running", "{job_cli}");
    assert!(stand_in::count("app_secret") >= 1);
    assert!(std::fs::read_to_string(&cli_log).unwrap_or_default().contains("claim-attested"));
    assert_eq!(b_cli.store().deposit(id_ready).unwrap()["claim_early"], true);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_cli);
}
