// SPDX-License-Identifier: MIT OR Apache-2.0
//! Taking a deposit back (takeback.rs) against a stand-in Ethereum and a stand-in helper: when it opens, whose secret is
//! taken, what the helper is given, what is kept, and the transaction at the end.

use super::*;
use crate::takeback::*;
use crate::util::{sha256, to_hex};
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

const BASE: u64 = 12_424_400;
const AMOUNT: u128 = 10_000_000_000_000_000;
const MASTER: [u8; 32] = [0x5a; 32];
const FINAL: [u8; 32] = [0xf1; 32];
const IMAGE: [u8; 32] = [0x5e; 32];
const GATE: [u8; 20] = [0xe5; 20];
const TO: &str = "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F";

#[derive(Default)]
struct Chain {
    logs: Vec<Value>,
    down: u64,
    fin: [u8; 32],
    frozen: bool,
    spent: bool,
    old_vault: bool,
    verify_ok: bool,
    offline: bool,
    verified: Vec<Vec<u8>>,
    seen: Vec<Vec<u8>>,
}
struct Eth(Arc<Mutex<Chain>>);

impl eth::EthSource for Eth {
    fn describe(&self) -> String {
        "fake Sepolia".into()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let mut s = self.0.lock().unwrap();
        if s.offline {
            return Err("connection refused".into());
        }
        s.seen.push(data.to_vec());
        let sel = |sig: &str| util::selector(sig) == data[..4];
        if to == &GATE {
            if sel("VERSION()") {
                return Ok([&eth::word_u64(32)[..], &eth::word_u64(5)[..], b"3.2.0", &[0u8; 27][..]].concat());
            }
            if sel("verify(bytes,bytes32,bytes32)") {
                s.verified.push(data.to_vec());
                return if s.verify_ok { Ok(vec![]) } else { Err("execution reverted: VerificationFailed".into()) };
            }
            return Err("execution reverted".into());
        }
        let new = |v: [u8; 32]| if s.old_vault { Err("execution reverted".to_owned()) } else { Ok(v.to_vec()) };
        if sel("windDownAt()") {
            new(eth::word_u64(s.down))
        } else if sel("finalState()") {
            new(s.fin)
        } else if sel("reclaimsFrozen()") {
            new(eth::word_u64(u64::from(s.frozen)))
        } else if sel("reclaimNullifierSpent(bytes32)") {
            new(eth::word_u64(u64::from(s.spent && data[4..36] == reclaim_nullifier(&MASTER))))
        } else if sel("reclaimImageId()") {
            new(IMAGE)
        } else if sel("depositCount()") {
            Ok(eth::word_u64(s.logs.iter().filter(|l| l["topics"][0] == hex0x(&eth::deposit_topic())).count() as u64).to_vec())
        } else if sel("verifier()") {
            Ok(eth::word_address(&GATE).to_vec())
        } else {
            Err("execution reverted".into())
        }
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        Ok(eth::BlockInfo { number: BASE + if tag == "finalized" { 100 } else { 200 }, hash: "0x00".into(), timestamp: 1_800_000_000 })
    }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> {
        Ok(None)
    }
    fn logs(&self, _: &[u8; 20], t: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        Ok(self.0.lock().unwrap().logs.iter().filter(|l| l["topics"][0] == hex0x(t)).filter(|l| (from..=to).contains(&eth::quantity(&l["blockNumber"]).unwrap())).cloned().collect())
    }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
        Ok(1)
    }
    fn chain_id(&self) -> Result<u64, String> {
        Ok(11_155_111)
    }
    fn history(&self, _: &[u8; 20]) -> Result<(u64, u128), String> {
        Ok((1, 1))
    }
}

struct World {
    b: Bridge,
    eth: Arc<Mutex<Chain>>,
    file: String,
    state: String,
    commitment: [u8; 32],
    account: [u8; 32],
    leaves: Vec<[u8; 32]>,
}

fn claim_file(d: &Deployment, account: &str, master: Option<&[u8; 32]>) -> (Value, [u8; 32]) {
    let k = sha256(&[b"RFP022/ck", master.unwrap_or(&MASTER)]);
    let acct = util::lez_account(account.rsplit('/').next().unwrap()).unwrap();
    let c = wallet::deposit_commitment(&k, &acct, &[0; 20], AMOUNT, &util::hex32(&d.cfg_id).unwrap());
    let f = json!({ "format": "logos-bridge-claim", "version": 1, "chainId": d.chain_id, "vault": eth::addr_hex(&d.vault), "cfgId": d.cfg_id, "token": { "address": eth::addr_hex(&[0; 20]) },
        "denominationIndex": 0, "amount": AMOUNT.to_string(), "logosAccount": account, "masterSecret": master.map(|m| hex0x(m)), "claimKey": hex0x(&k), "commitment": hex0x(&c) });
    (f, c)
}

fn deposit_log(cfg: &[u8; 32], leaves: &mut Vec<[u8; 32]>, c: &[u8; 32], block: u64) -> Value {
    leaves.push(store::deposit_leaf(cfg, &[0; 20], AMOUNT, c));
    let data = [eth::word_u64(0), *c, eth::word_u64(leaves.len() as u64 - 1), sendback::root_of(leaves)].concat();
    json!({ "topics": [hex0x(&eth::deposit_topic()), hex0x(&[0; 32])], "data": hex0x(&data), "blockNumber": format!("0x{block:x}"), "transactionHash": format!("0x{}", "ab".repeat(32)) })
}

/// A bridge shut down with its last update in; the person's deposit is the second of three.
fn world(name: &str) -> World {
    wallet::stand_in::reset();
    let dir = std::env::temp_dir().join(format!("lez-bridge-takeback-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = config::builtin("sepolia-v9").unwrap();
    let account = sha256(&[b"depositor"]);
    let (f, commitment) = claim_file(&d, &format!("Private/{}", lez::b58(&account)), Some(&MASTER));
    let (file, state) = (dir.join("claim.json"), dir.join("next-state.bin"));
    std::fs::write(&file, f.to_string()).unwrap();
    std::fs::write(&state, b"public state").unwrap();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let mut leaves = Vec::new();
    let logs = [([1; 32], 5), (commitment, 6), ([3; 32], 7)].iter().map(|(c, n)| deposit_log(&cfg, &mut leaves, c, BASE + n)).collect();
    let eth = Arc::new(Mutex::new(Chain { logs, down: 1_799_000_000, fin: FINAL, verify_ok: true, ..Default::default() }));
    let mut cfgn = Config::default();
    cfgn.deployment = d;
    let b = Bridge { data: dir.join("data"), cfg: cfgn, fixtures: None, registry_cache: None, eth_override: Some(Box::new(Eth(eth.clone()))), relayed: Default::default() };
    World { b, eth, file: file.display().to_string(), state: state.display().to_string(), commitment, account, leaves }
}

/// The stand-in helper: answers `check-reclaim`, keeps what it was given beside itself, writes `journal`.
fn helper(w: &mut World, name: &str, body: &str) -> PathBuf {
    let dir = w.b.data.join(name);
    std::fs::create_dir_all(dir.join("release-prover")).unwrap();
    let p = dir.join("release-prover/release-prover.sh");
    std::fs::write(&p, format!("#!/bin/sh\necho \"$@\" >> {0}/asked\nif [ \"$1\" = check-reclaim ]; then echo '{{\"format\":1,\"ok\":true,\"reason\":null}}'; exit 0; fi\nfor a in \"$@\"; do [ \"$prev\" = --out ] && out=$a; prev=$a; done\ncat > {0}/stdin\n{body}\n", dir.display())).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    w.b.relayed.helper_dir = Some(dir.clone());
    dir
}

fn ok(v: &str) -> Value {
    let r: Value = serde_json::from_str(v).unwrap();
    assert_eq!(r["success"], true, "{r}");
    r["value"].clone()
}
fn err(v: &str) -> String {
    let r: Value = serde_json::from_str(v).unwrap();
    assert_eq!(r["success"], false, "{r}");
    r["error"].as_str().unwrap().to_owned()
}
fn opts(w: &World, to: &str) -> String {
    json!({ "recipient": to, "state_file": w.state }).to_string()
}
fn settled(w: &mut World) -> Value {
    for _ in 0..80 {
        let v = ok(&w.b.take_backs())["take_backs"][0].clone();
        if v["stage"] != "proving" {
            return v;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the proof never ended");
}
fn journal(w: &World, to: &str) -> Vec<u8> {
    reclaim_journal(&util::hex32(&w.b.cfg.deployment.cfg_id).unwrap(), &sendback::root_of(&w.leaves), &FINAL, &reclaim_nullifier(&MASTER), &[0; 20], AMOUNT, &util::eth_address(to).unwrap())
}
fn proof(w: &World, to: &str) -> String {
    format!("echo {} > $out/journal.hex\necho proof > $out/receipt.bin", hex0x(&journal(w, to)))
}

#[test]
fn it_opens_only_after_the_shutdown_and_the_last_update() {
    let mut w = world("opens");
    let f = w.file.clone();
    let mut at = |down: u64, fin: [u8; 32], frozen: bool, old: bool| {
        { let mut e = w.eth.lock().unwrap(); (e.down, e.fin, e.frozen, e.old_vault) = (down, fin, frozen, old); }
        let v = ok(&w.b.take_back_check(f.clone()));
        let p = w.b.take_back_prove(f.clone(), json!({ "recipient": TO, "state_file": w.state }).to_string());
        (v["stage"].as_str().unwrap().to_owned(), v["reason"].as_str().unwrap().to_owned(), p)
    };
    for (now, stage, why) in [((0, [0; 32], false, false), "running", NOT_SHUT_DOWN), ((9, [0; 32], false, false), "closing", NOT_FINAL), ((9, FINAL, true, false), "paused", PAUSED), ((0, [0; 32], false, true), "never", NO_WAY_BACK)] {
        let (s, reason, p) = at(now.0, now.1, now.2, now.3);
        assert_eq!((s.as_str(), reason.as_str()), (stage, why));
        assert_eq!(err(&p), why, "and no proof is started");
    }
    let (s, _, p) = at(9, FINAL, false, false);
    assert_eq!(s, "ready");
    assert_eq!(ok(&p)["needs"], "prover", "without a helper it says so and starts nothing");
    // A deposit newer than Ethereum's final block: not yet.
    w.eth.lock().unwrap().logs[1]["blockNumber"] = json!(format!("0x{:x}", BASE + 150));
    w.eth.lock().unwrap().logs[2]["blockNumber"] = json!(format!("0x{:x}", BASE + 151));
    w.b.relayed = Default::default();
    let _ = std::fs::remove_dir_all(&w.b.data);
    let v = ok(&w.b.take_back_check(f.clone()));
    assert_eq!((v["stage"].as_str(), v["reason"].as_str()), (Some("closing"), Some(NOT_FINAL_DEPOSIT)));
    // An endpoint that is down is not a vault without the function.
    w.eth.lock().unwrap().offline = true;
    assert!(!err(&w.b.take_back_check(f)).contains("no way"));
    assert_eq!(ok(&w.b.take_backs())["take_backs"], json!([]));
}

#[test]
fn the_helper_gets_the_public_facts_and_the_secret_only_on_stdin() {
    let mut w = world("prove");
    let body = proof(&w, TO);
    let h = helper(&mut w, "good", &body);
    let c = ok(&w.b.take_back_check(w.file.clone()));
    assert_eq!((c["stage"].as_str(), c["amount_text"].as_str(), c["helper"].as_bool()), (Some("ready"), Some("0.01 ETH"), Some(true)), "{c}");
    let p = ok(&w.b.take_back_prove(w.file.clone(), opts(&w, TO)));
    assert_eq!((p["stage"].as_str(), p["recipient"].as_str()), (Some("proving"), Some(TO)), "{p}");
    let v = settled(&mut w);
    assert_eq!((v["stage"].as_str(), v["text"].as_str()), (Some("proved"), Some(LAST_STEP)), "{v}");
    assert_eq!(std::fs::read_to_string(h.join("stdin")).unwrap(), hex0x(&MASTER));
    let d = w.b.cfg.deployment.clone();
    let asked = std::fs::read_to_string(h.join("asked")).unwrap();
    for part in [format!("check-reclaim --image-id {} --verifier 3.2.0\n", hex0x(&IMAGE)), "reclaim --secret-file /dev/stdin".into(), format!("--dest {}", hex0x(&w.account)), format!("--vault {}", eth::addr_hex(&d.vault)),
        format!("--program-id {}", hex0x(&util::lez_account(&d.bridge_program).unwrap())), format!("--zone-id {}", d.bridge["zone_id"].as_str().unwrap()), format!("--final-state {}", hex0x(&FINAL)), format!("--state {}", w.state),
        format!("--recipient {}", TO.to_lowercase()), "--relay-fee 0".into(), format!("--image-id {} --verifier 3.2.0 --prove", hex0x(&IMAGE))] {
        assert!(asked.contains(&part), "{part} not in {asked}");
    }
    let leaves = std::fs::read_to_string(w.b.data.join("take-back").join(v["id"].as_str().unwrap()).join("leaves.txt")).unwrap();
    assert_eq!(leaves, w.leaves.iter().map(|l| hex0x(l) + "\n").collect::<String>());
    // The secret, and the claim key it gives, are in no reply, argument, file of the app or request to Ethereum.
    let mut all = asked + &v.to_string() + &c.to_string() + &p.to_string();
    let mut dirs = vec![w.b.data.clone()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(d).unwrap().flatten() {
            if e.path().is_dir() { dirs.push(e.path()) } else if e.path() != h.join("stdin") { all += &String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()) }
        }
    }
    all += &w.eth.lock().unwrap().seen.iter().map(|c| to_hex(c)).collect::<String>();
    assert!(!all.contains(&to_hex(&MASTER)) && !all.contains(&to_hex(&sha256(&[b"RFP022/ck", &MASTER]))));
}

#[test]
fn only_the_right_file_and_a_safe_address_are_taken() {
    let mut w = world("files");
    let body = proof(&w, TO);
    helper(&mut w, "good", &body);
    let d = w.b.cfg.deployment.clone();
    let acct = format!("Private/{}", lez::b58(&w.account));
    let (mut f, _) = claim_file(&d, &acct, None);
    assert_eq!(err(&w.b.take_back_check(f.to_string())), NO_MASTER, "a claim key alone can be public");
    f["masterSecret"] = json!(hex0x(&[9; 32]));
    assert!(err(&w.b.take_back_check(f.to_string())).contains("damaged"));
    let (other, _) = claim_file(&d, &acct, Some(&[8; 32]));
    assert!(err(&w.b.take_back_check(other.to_string())).contains("isn't in this bridge's vault"));
    // What `lez-bridge deposit-secret` writes: known only for a deposit this computer lists.
    let bare = format!("{}\n", hex0x(&MASTER));
    assert!(err(&w.b.take_back_check(bare.clone())).contains("Find my money"));
    let c = hex0x(&w.commitment);
    w.b.store().put_deposit(store::new_deposit(&eth::addr_hex(&[0; 20]), "ETH", 0, AMOUNT, &lez::b58(&w.account), "private", &c, "", "names")).unwrap();
    assert_eq!(ok(&w.b.take_back_check(bare))["stage"], "ready");
    for to in ["", "0x12", "0x0000000000000000000000000000000000000000", &eth::addr_hex(&d.vault), "0x37a46E7334Dd061E0C7E2298247EE9278d0d321f"] {
        err(&w.b.take_back_prove(w.file.clone(), opts(&w, to)));
    }
    assert!(err(&w.b.take_back_prove(w.file.clone(), json!({ "recipient": TO, "state_file": "/nowhere" }).to_string())).contains("final list of claims"));
    assert_eq!(ok(&w.b.take_backs())["take_backs"], json!([]), "nothing was started");
}

#[test]
fn a_claimed_deposit_a_wrong_proof_and_a_retry() {
    let mut w = world("fails");
    helper(&mut w, "claimed", "echo 'Error: this deposit was claimed on Logos, so there is nothing to take back'; exit 5");
    ok(&w.b.take_back_prove(w.file.clone(), opts(&w, TO)));
    let v = settled(&mut w);
    assert!(v["stage"] == "stopped" && v["error"].as_str().unwrap().contains("was claimed on Logos"), "{v}");
    // A proof that pays someone else is never offered.
    let body = proof(&w, "0x1111111111111111111111111111111111111111");
    helper(&mut w, "other", &body);
    ok(&w.b.take_back_prove(w.file.clone(), opts(&w, TO)));
    let v = settled(&mut w);
    assert!(v["stage"] == "stopped" && v["error"].as_str().unwrap().contains("not for this deposit"), "{v}");
    let body = proof(&w, TO);
    helper(&mut w, "good", &body);
    ok(&w.b.take_back_prove(w.file.clone(), opts(&w, TO)));
    assert_eq!(settled(&mut w)["stage"], "proved");
    assert_eq!(ok(&w.b.take_backs())["take_backs"].as_array().unwrap().len(), 1, "one deposit, one row");
}

#[test]
fn the_short_proof_is_checked_and_paid_means_ethereum_s_own_event() {
    let mut w = world("seal");
    let body = proof(&w, TO);
    helper(&mut w, "good", &body);
    let id = ok(&w.b.take_back_prove(w.file.clone(), opts(&w, TO)))["id"].as_str().unwrap().to_owned();
    settled(&mut w);
    let seal = [&withdraw::SELECTOR_V3_2[..], &[7u8; 256]].concat();
    assert!(err(&w.b.take_back_seal(id.clone(), "0x1234".into())).contains("short form"));
    w.eth.lock().unwrap().verify_ok = false;
    assert!(err(&w.b.take_back_seal(id.clone(), hex0x(&seal))).contains("Nothing was kept"));
    w.eth.lock().unwrap().verify_ok = true;
    let v = ok(&w.b.take_back_seal(id, hex0x(&seal)));
    assert_eq!(v["stage"], "sealed");
    let digest = sha256(&[&journal(&w, TO)]);
    assert_eq!(w.eth.lock().unwrap().verified.last().unwrap(), &sendback::verify_calldata(&seal, &IMAGE, &digest));
    let data = reclaim_calldata(&seal, &sendback::root_of(&w.leaves), &reclaim_nullifier(&MASTER), &[0; 20], 0, &util::eth_address(TO).unwrap());
    assert_eq!(v["transaction"], json!({ "to": util::checksum_address(&w.b.cfg.deployment.vault), "value": "0", "data": hex0x(&data) }));
    // Spent, but the event isn't there yet: not "paid".
    w.eth.lock().unwrap().spent = true;
    assert_eq!(ok(&w.b.take_backs())["take_backs"][0]["stage"], "sealed");
    let ev = [eth::word_u64(0), eth::word_address(&util::eth_address(TO).unwrap()), [0; 32], [0; 32]].concat();
    w.eth.lock().unwrap().logs.push(json!({ "topics": [hex0x(&reclaimed_topic()), hex0x(&reclaim_nullifier(&MASTER)), hex0x(&[0; 32])], "data": hex0x(&ev), "blockNumber": format!("0x{:x}", BASE + 150), "transactionHash": format!("0x{}", "cd".repeat(32)) }));
    let v = ok(&w.b.take_backs())["take_backs"][0].clone();
    assert_eq!((v["stage"].as_str(), v["paid_to"].as_str(), v["paid_tx"].as_str().map(str::len)), (Some("paid"), Some(TO), Some(66)), "{v}");
    assert_eq!(ok(&w.b.take_back_check(w.file.clone()))["stage"], "paid");
}

/// Pinned to `lez-bridge/reclaim/fixtures/reclaim_vector.json` (deposit0) and to `cast calldata`.
#[test]
fn the_public_values_and_the_transaction_are_the_vault_s() {
    let h = |t: &str| util::hex32(t).unwrap();
    let to = util::eth_address("0x1bfc4443884ae3b752851b98621f66bd8f3d3d9e").unwrap();
    let mut token = [0u8; 20];
    token[19] = 0xaa;
    let root = h("0xaab027569e21a5d573bf2126a0545fe84416d42999deb5317756f761788a0665");
    let nf = h("0xbe77963699b8e6886169bc50d1d107b41da9704cf86bab18b95bc18975b939d1");
    let j = reclaim_journal(&h("0x5da920fc38f4f4750c2ed8cc5eb8771f3547ecb4b99a8b7eefbf767731b5cfbc"), &root, &h("0xf5862b266810691b0a506c6333e4497eb205cd32f9697943a9d636f70e85186d"), &nf, &token, 100_000_000, &to);
    assert_eq!(hex0x(&sha256(&[&j])), "0xef0a43af1af44653db7583343b82892ac22306c438ed4c12246cd3e965460fe9");
    assert_eq!(hex0x(&util::keccak(&reclaim_calldata(&[0x2f, 0x34, 0xb7, 0x62, 5], &root, &nf, &token, 2, &to))), "0xd98365dfbe8dafa598ac58f8d1f4100c5abfd314c0143bb86f12e23d9ffaaa19");
}
