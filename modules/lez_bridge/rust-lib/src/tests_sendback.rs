// SPDX-License-Identifier: MIT OR Apache-2.0
//! "Send back to Ethereum" (sendback.rs) end to end against a stand-in Names Wallet, a stand-in
//! bridge test network and a stand-in Sepolia: plan (the exit secret through `app_secret`), the
//! burn call, the Names Wallet's refusal today, the relay, the block, the update on Ethereum,
//! the witness, the seal checked by the verifier, the delay, the release code, the release.

use super::*;
use crate::lez::{LezRpc, Problem};
use crate::sendback::*;
use crate::util::{sha256, to_hex};
use crate::wallet::stand_in;
use crate::withdraw::{decode_release, WithdrawTo};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

const PAYER: &str = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT";
const CHANNEL: &str = "2da7f7dfb6e51a28c942ea80391aa518253ec515e98d28cb4d83cc9e16ff5374";
const DENOM: u128 = 10_000_000_000_000_000;
const BASE: u64 = 12_200_000;

fn bytes_json(b: &[u8]) -> Value {
    Value::from(b.iter().map(|x| json!(x)).collect::<Vec<_>>())
}

fn config_bytes(d: &config::Deployment, lez_burns: u64) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(util::hex32(&d.cfg_id).unwrap());
    b.extend(d.vault);
    b.extend(d.chain_id.to_le_bytes());
    b.extend(util::hex32(&format!("0x{CHANNEL}")).unwrap());
    b.extend([0u8; 32]);
    b.extend(util::lez_account(&d.token_program).unwrap());
    b.extend([7u8; 32]);
    b.push(0);
    b.extend([7u8; 32]);
    b.extend([7u8; 32]);
    b.extend([0, 0]);
    b.extend(1u32.to_le_bytes());
    b.extend([0u8; 20]);
    b.extend(util::lez_account(&d.tokens[0].definition).unwrap());
    b.push(18);
    b.extend(3u32.to_le_bytes());
    for x in [DENOM, DENOM * 10, DENOM * 100] {
        b.extend(x.to_le_bytes());
    }
    b.extend(3u32.to_le_bytes());
    b.extend([0u8; 24]);
    b.extend(3u32.to_le_bytes());
    b.extend(lez_burns.to_le_bytes());
    b.extend([0u8; 16]);
    b.extend([0u8; 32]);
    b.extend([1, 0, 0]);
    b.push(0);
    b.extend(25_000_000u128.to_le_bytes());
    b
}

fn holding(def: &str, v: u128) -> Vec<u8> {
    let mut b = vec![0u8];
    b.extend(1u32.to_le_bytes());
    b.extend(util::lez_account(def).unwrap());
    b.extend(v.to_le_bytes());
    b
}

#[derive(Default)]
struct NetState {
    url: Option<String>,
    accounts: HashMap<String, Value>,
    tx_blocks: HashMap<String, u64>,
    tx_receipts: HashMap<String, Value>,
    relayed: Vec<String>,
    tip: u64,
    blocks: HashMap<u64, Vec<u8>>,
    burns: bool,
    /// Methods answered "429, slow down" this many more times.
    throttle: HashMap<String, u32>,
    /// Scripted RPC results returned for the next call(s) to a method (`None` = answer normally).
    fail_next: HashMap<String, VecDeque<Option<Problem>>>,
    /// If set, any `getBlockRange` asking for more than this many blocks times out transiently.
    timeout_range_over: Option<u64>,
    /// Stand-in clock advance (ms) on each transient `getBlockRange` timeout.
    timeout_delay_ms: u64,
    /// Stand-in clock advance (ms) on each successful `getBlockRange` reply.
    range_delay_ms: u64,
    asked: Vec<String>,
    /// Every request whole, as it would leave this computer.
    sent: Vec<String>,
    ranges_asked: Vec<(u64, u64)>,
    /// The settlement service: whether it is available, what it was handed, the status it answers.
    settle_on: bool,
    settled: Vec<Value>,
    settle_status: Value,
    /// What `bridge_settle` answers (null: accepted).
    settle_answer: Value,
    /// What `bridge_settleInfo` answers (null: every field, for this vault).
    settle_info: Value,
}

/// `bridge_settleInfo` with every field the service sends, for the built-in bridges (`image`: their release program).
pub(crate) fn payout_info(available: bool, image: &[u8; 32]) -> Value {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    let mut v = ex["info"][if available { "available" } else { "unavailable" }].clone();
    v["vaults"] = config::builtin_names().iter().filter_map(|n| config::builtin(n)).map(|d| json!(eth::addr_hex(&d.vault))).collect();
    v["release_image"] = json!(hex0x(image));
    if !available {
        v["reason"] = json!("The payout service is not set up yet.");
    }
    v
}

struct Net(Mutex<NetState>);

impl LezRpc for Net {
    fn describe(&self) -> String {
        self.0
            .lock()
            .unwrap()
            .url
            .clone()
            .unwrap_or_else(|| "stand-in".into())
    }
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        let mut s = self.0.lock().unwrap();
        s.asked.push(method.to_owned());
        s.sent.push(format!("{method} {params}"));
        if let Some(Some(p)) = s.fail_next.get_mut(method).and_then(VecDeque::pop_front) {
            if method == "getBlockRange" {
                let (a, b) = (params[0].as_u64().unwrap(), params[1].as_u64().unwrap());
                s.ranges_asked.push((a, b));
                if p.is_transient() && s.timeout_delay_ms > 0 {
                    stand_in::advance_ms(s.timeout_delay_ms);
                }
            }
            return Err(p);
        }
        if let Some(n) = s.throttle.get_mut(method).filter(|n| **n > 0) {
            *n -= 1;
            return Err(Problem {
                code: "rate_limited",
                message: "the bridge test network's endpoint asks us to slow down".into(),
                retry_after: Some(10),
                transient: false,
                not_sent: true,
                http_status: Some(429),
                unreadable_reply: false,
                rpc_code: None,
                json_body: false,
            });
        }
        match method {
            "getAccount" => Ok(s.accounts.get(params[0].as_str().unwrap()).cloned().unwrap_or(Value::Null)),
            "bridge_relayInfo" => Ok(json!({ "payer": PAYER, "max_gas": 250000, "max_fee": "2500000", "burns": s.burns })),
            "getLastBlockId" => Ok(json!(s.tip)),
            "getFeeState" => Ok(json!({ "base_fee_exec": 8, "base_fee_stor": 1 })),
            "getBlockRange" => {
                let (a, b) = (params[0].as_u64().unwrap(), params[1].as_u64().unwrap());
                assert!(b >= a && b - a < 100, "at most 100 blocks a call");
                s.ranges_asked.push((a, b));
                if let Some(limit) = s.timeout_range_over {
                    if b - a + 1 > limit {
                        if s.timeout_delay_ms > 0 {
                            stand_in::advance_ms(s.timeout_delay_ms);
                        }
                        return Err(lez::http_transport_problem("https://lez.nameswallet.app/", "timed out"));
                    }
                }
                if s.range_delay_ms > 0 {
                    stand_in::advance_ms(s.range_delay_ms);
                }
                Ok(Value::from((a..=b).map(|i| s.blocks.get(&i).map_or_else(|| bytes_json(&[1, 2, 3]), |x| bytes_json(x))).collect::<Vec<_>>()))
            }
            "getBlock" => Ok(s.blocks.get(&params[0].as_u64().unwrap()).map_or_else(|| bytes_json(&[1, 2, 3]), |b| bytes_json(b))),
            "bridge_relayBurn" => {
                s.relayed.push(params[0].as_str().unwrap().to_owned());
                Ok(json!({ "ok": true, "tx_hash": "cd".repeat(32) }))
            }
            "getTransaction" => Ok(s.tx_blocks.get(params[0].as_str().unwrap()).map_or(Value::Null, |b| json!(["tx", b]))),
            "getTransactionReceipt" => {
                let h = params[0].as_str().unwrap();
                if let Some(v) = s.tx_receipts.get(h) {
                    Ok(v.clone())
                } else if s.tx_blocks.contains_key(h) {
                    Ok(json!({ "success": true, "fee": { "gas_exec": 100, "gas_stor": 0, "fee_base": 8, "tip": 0, "refund": 0 } }))
                } else {
                    Ok(Value::Null)
                }
            }
            "getChannelId" => Ok(json!(CHANNEL)),
            "bridge_settleInfo" => Ok(if s.settle_info.is_null() { payout_info(s.settle_on, &IMAGE) } else { s.settle_info.clone() }),
            "bridge_settle" => {
                s.settled.push(params[0].clone());
                if !s.settle_answer.is_null() {
                    return Ok(s.settle_answer.clone());
                }
                Ok(json!({ "ok": true, "id": "0x".to_owned() + &"5a".repeat(32), "stage": "queued" }))
            }
            "bridge_settleStatus" => {
                assert_eq!(params[0], "0x".to_owned() + &"5a".repeat(32));
                if s.settle_status == "unserved" {
                    return Err(Problem::new("refused", "method not allowed".into()));
                }
                Ok(s.settle_status.clone())
            }
            _ => Err(Problem::new("refused", format!("not served: {method}"))),
        }
    }
}

#[derive(Default)]
struct EthState {
    logs: Vec<Value>,
    leaves: Vec<[u8; 32]>,
    releasable_at: u64,
    spent: bool,
    eth_burns: u64,
    verify_ok: bool,
    verified: Vec<Vec<u8>>,
    /// Every address read (calls and logs), to tell which vault a send-back was read on.
    seen: Vec<[u8; 20]>,
    /// What `history` answers (transactions sent, balance); None: the read fails.
    history: Option<(u64, u128)>,
    /// When `Some(tip)`, `GATE` acts as an `L1SigGate` reporting `checkpointTipId() == tip`.
    checkpoint_tip_id: Option<u64>,
    /// Everything sent to the server in a call, to prove what it was never told.
    calls: Vec<Vec<u8>>,
    /// Per-nullifier spent flags for `releaseNullifierSpent(bytes32)`.
    spent_nullifiers: std::collections::HashSet<[u8; 32]>,
    /// The vault's `releaseImageId()`; `None`: `IMAGE`.
    image: Option<[u8; 32]>,
    /// When a topic0 is present here, `logs()` fails with this error message.
    fail_logs_topic: HashMap<[u8; 32], String>,
    /// Topics queried via `logs()` (one entry per chunk request).
    logs_topics: Vec<[u8; 32]>,
    /// Every call fails.
    down: bool,
}

struct FakeEth(Arc<Mutex<EthState>>);

const GATE: [u8; 20] = [0xe5; 20];
const IMAGE: [u8; 32] = [0x6b; 32];

impl eth::EthSource for FakeEth {
    fn describe(&self) -> String {
        "fake Sepolia".into()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        let mut s = self.0.lock().unwrap();
        s.seen.push(*to);
        s.calls.push(data.to_vec());
        if s.down {
            return Err("connection refused".into());
        }
        let sel = |sig: &str| util::selector(sig) == data[..4];
        if to == &GATE {
            if sel("VERSION()") {
                return Ok([&eth::word_u64(32)[..], &eth::word_u64(5)[..], b"3.2.0", &[0u8; 27][..]].concat());
            }
            if sel("verify(bytes,bytes32,bytes32)") {
                s.verified.push(data.to_vec());
                return if s.verify_ok { Ok(vec![]) } else { Err("execution reverted: VerificationFailed".into()) };
            }
            if let Some(tip_id) = s.checkpoint_tip_id {
                if sel("CONTEST_WINDOW()") {
                    return Ok(eth::word_u64(86_400).to_vec());
                }
                if sel("checkpointTipId()") {
                    return Ok(eth::word_u64(tip_id).to_vec());
                }
                if sel("halted()") {
                    return Ok(eth::word_u64(0).to_vec());
                }
                if sel("dead()") {
                    return Ok(eth::word_u64(0).to_vec());
                }
                if sel("usable()") {
                    return Ok(eth::word_u64(1).to_vec());
                }
                if sel("pending()") {
                    return Ok(vec![0u8; 14 * 32]);
                }
                if sel("dispute()") {
                    return Ok(vec![0u8; 4 * 32]);
                }
            }
            return Err("execution reverted".into());
        }
        Ok(if sel("exitCount()") {
            eth::word_u64(s.leaves.len() as u64).to_vec()
        } else if sel("exitRoot()") {
            root_of(&s.leaves).to_vec()
        } else if sel("counters(address,uint256)") {
            [eth::word_u64(1), eth::word_u64(1), eth::word_u64(s.eth_burns), eth::word_u64(0)].concat()
        } else if sel("releasableAt(address,bytes32)") {
            eth::word_u64(s.releasable_at).to_vec()
        } else if sel("releaseNullifierSpent(bytes32)") {
            let nf: [u8; 32] = data[4..36].try_into().unwrap();
            let is_spent = s.spent || s.spent_nullifiers.contains(&nf);
            eth::word_u64(u64::from(is_spent)).to_vec()
        } else if sel("verifier()") {
            eth::word_address(&GATE).to_vec()
        } else if sel("releaseImageId()") {
            s.image.unwrap_or(IMAGE).to_vec()
        } else {
            return Err(format!("unexpected call {}", to_hex(&data[..4])));
        })
    }
    fn block(&self, _: &str) -> Result<eth::BlockInfo, String> {
        Ok(eth::BlockInfo { number: BASE + 500, hash: "0x00".into(), timestamp: 1_800_000_000 })
    }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> {
        Ok(None)
    }
    fn logs(&self, address: &[u8; 20], t: &[u8; 32], from: u64, to: u64) -> Result<Vec<Value>, String> {
        let mut s = self.0.lock().unwrap();
        s.seen.push(*address);
        s.logs_topics.push(*t);
        if let Some(err) = s.fail_logs_topic.get(t).cloned() {
            return Err(err);
        }
        if *t == released_topic() && from <= BASE + 490 && BASE + 490 <= to {
            return Ok(s.spent_nullifiers.iter().map(|n| json!({ "topics": [hex0x(t), hex0x(n)], "data": "0x", "blockNumber": format!("0x{:x}", BASE + 490), "transactionHash": format!("0x{}", "99".repeat(32)) })).collect());
        }
        Ok(s.logs.iter().filter(|l| l["topics"][0].as_str() == Some(hex0x(t).as_str()))
            .filter(|l| { let b = u64::from_str_radix(l["blockNumber"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap(); b >= from && b <= to })
            .cloned().collect())
    }
    fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> {
        Ok(0)
    }
    fn chain_id(&self) -> Result<u64, String> {
        Ok(11_155_111)
    }
    fn history(&self, _: &[u8; 20]) -> Result<(u64, u128), String> {
        self.0.lock().unwrap().history.ok_or_else(|| "rpc down".to_owned())
    }
}

fn update_log(first: u64, all: &[[u8; 32]], new: &[[u8; 32]], block: u64) -> Value {
    let mut d = Vec::new();
    d.extend([0u8; 32]);
    d.extend([1u8; 32]);
    d.extend(root_of(all));
    d.extend(eth::word_u64(first));
    d.extend(eth::word_u64(0xa0));
    d.extend(eth::word_u64(new.len() as u64));
    for l in new {
        d.extend(l);
    }
    json!({ "topics": [hex0x(&update_topic())], "data": hex0x(&d), "blockNumber": format!("0x{block:x}"), "transactionHash": format!("0x{}", "ef".repeat(32)) })
}

fn value_at(i: u64) -> [u8; 32] {
    sha256(&[b"exit value", &i.to_be_bytes()])
}

struct World {
    b: Bridge,
    net: Arc<Net>,
    eth: Arc<Mutex<EthState>>,
    acct: String,
    code: String,
    recipient: [u8; 20],
}

fn world(name: &str, deployment: &str) -> World {
    stand_in::reset();
    let dir = std::env::temp_dir().join(format!("lez-bridge-sendback-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = config::builtin(deployment).unwrap();
    let acct = lez::b58(&sha256(&[b"burner", name.as_bytes()]));
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let mut accounts = HashMap::new();
    accounts.insert(lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED)), json!({ "nonce": 0, "data": { "actor_states": { d.bridge_program.clone(): bytes_json(&config_bytes(&d, 0)) } } }));
    accounts.insert(acct.clone(), json!({ "nonce": 1, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM * 2)) } } }));
    let net = Arc::new(Net(Mutex::new(NetState {
        url: Some(format!("https://stand-in-{name}.test/")),
        accounts,
        tip: 100,
        ..Default::default()
    })));
    let eth = Arc::new(Mutex::new(EthState { verify_ok: true, ..Default::default() }));
    let mut cfg = Config::default();
    cfg.deployment = d.clone();
    let mut b = Bridge { data: dir.join("data"), cfg, fixtures: None, registry_cache: None, eth_override: Some(Box::new(FakeEth(eth.clone()))), relayed: Default::default() };
    b.relayed.rpc_override = Some(net.clone());
    b.registry_cache = Some((util::now_ms(), json!({ "tokens": [{ "symbol": "ETH", "denoms": [
        { "value": DENOM.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" }] }] })));
    let recipient = [0x11u8; 20];
    let code = WithdrawTo { chain_id: d.chain_id, vault: d.vault, recipient, fee_choice: 0 }.encode();
    stand_in::answer("granted_accounts", json!({ "connected": true, "accounts": [{ "account": format!("Public/{acct}"), "account_kind": "public" }] }));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": CHANNEL } }));
    stand_in::handle("app_secret", |args| {
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        assert_eq!(args[1], "RFP022/exit");
        let values: Vec<String> = (first..first + n).map(|i| hex0x(&value_at(i))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": values }, "error": null })
    });
    World { b, net, eth, acct, code, recipient }
}

fn ok(v: &str) -> Value {
    let r: Value = serde_json::from_str(v).unwrap();
    assert_eq!(r["success"], true, "{r}");
    r["value"].clone()
}

#[test]
fn a_send_back_goes_from_the_code_to_the_release() {
    let mut w = world("flow", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let link = ok(&w.b.send_back_link());
    assert_eq!((link["available"].as_bool(), link["link"].as_str()), (Some(true), Some(PAGE_LINK)));
    let check = ok(&w.b.send_back_check(w.code.clone()));
    assert_eq!(check["ok"], true);
    assert_eq!(check["words_text"].as_str().unwrap().split(" \u{b7} ").count(), 4);

    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), format!("https://nameswallet.app/bridge/#{}", w.code)));
    assert_eq!(plan["stage"], "planned", "{plan}");
    let id = plan["id"].as_str().unwrap().to_owned();
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let e = wallet::exit_commitment(&value_at(0), &w.recipient, &[0; 20], DENOM, 0, &cfg);
    assert_eq!(plan["exit_commitment"], hex0x(&e), "index 0: nothing was recorded before");
    let stored = std::fs::read_to_string(w.b.data.join("positions.json")).unwrap() + &std::fs::read_to_string(w.b.data.join("wallet.json")).unwrap();
    assert!(!stored.contains(&to_hex(&value_at(0))), "the exit secret is never stored");
    assert!(!plan.to_string().contains(&to_hex(&value_at(0))));

    // A second plan to the same address takes the next index (never the same exit twice).
    let again = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), w.code.clone()));
    assert_eq!(again["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(1), &w.recipient, &[0; 20], DENOM, 0, &cfg)));

    let built = ok(&w.b.send_back_build(id.clone()));
    assert_eq!(built["call"]["program"], d.token_program);
    assert_eq!(built["call"]["privacy"], "bridge_public_burn");
    assert_eq!(built["call"]["fee"]["payer"], format!("Public/{PAYER}"));
    assert_eq!(built["message_len"], 145);
    assert!(built["call"]["message"].as_str().unwrap().ends_with(&to_hex(&e)));

    // A Names Wallet without `relayed_bridge_burn` is never asked to sign a burn.
    assert_eq!(plan["burn"]["can_sign"], false);
    let burn = ok(&w.b.send_back_burn(id.clone(), "{}".into()));
    assert_eq!(burn["needs"], "names_update", "{burn}");
    assert!(stand_in::asked().iter().all(|(m, _)| m != "propose_relayed_call"));

    // The Names app signed it (Part B): the relay sends it.
    let s = ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    assert_eq!(s["stage"], "burning");
    assert_eq!(w.net.0.lock().unwrap().relayed, vec!["abcd".to_owned()]);
    w.net.0.lock().unwrap().tip = 10_362;
    w.net.0.lock().unwrap().tx_blocks.insert("cd".repeat(32), 10_361);
    let acct_state = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
    w.net.0.lock().unwrap().accounts.insert(w.acct.clone(), acct_state);
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("burned"), Some(10_361)), "{s}");
    assert!(s["wait"]["what"].as_str().unwrap().contains("operator"));

    // The operator's update records it on Ethereum, after one other exit.
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    {
        let mut x = w.eth.lock().unwrap();
        let other = [0x44u8; 32];
        x.logs.push(update_log(0, &[other], &[other], BASE + 10));
        x.logs.push(update_log(1, &[other, leaf], &[leaf], BASE + 20));
        x.leaves = vec![other, leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["leaf_index"].as_u64()), (Some("recorded"), Some(1)), "{s}");
    assert_eq!(s["root"], hex0x(&root_of(&w.eth.lock().unwrap().leaves)));

    // No prover set: nothing is written or sent, and the person is told what is missing.
    let p = ok(&w.b.send_back_prove(id.clone()));
    assert_eq!(p["needs"], "prover");
    assert_eq!(p["message"], NO_HELPER);
    // The receipt arrives, then the seal: refused when the verifier refuses, kept when it accepts.
    let dir = w.b.data.join("send-back").join(&id);
    std::fs::create_dir_all(dir.join("run/prove")).unwrap();
    std::fs::write(dir.join("run/prove/receipt.bin"), b"r").unwrap();
    assert_eq!(ok(&w.b.send_back_status(id.clone()))["stage"], "proved");
    let seal = hex0x(&[withdraw::SELECTOR.to_vec(), vec![9u8; 256]].concat());
    w.eth.lock().unwrap().verify_ok = false;
    let refused: Value = serde_json::from_str(&w.b.send_back_seal(id.clone(), seal.clone())).unwrap();
    assert_eq!(refused["success"], false);
    w.eth.lock().unwrap().verify_ok = true;
    let s = ok(&w.b.send_back_seal(id.clone(), seal.clone()));
    assert_eq!(s["stage"], "wrapped");
    let call = w.eth.lock().unwrap().verified.last().cloned().unwrap();
    let journal = release_journal(&cfg, &root_of(&w.eth.lock().unwrap().leaves), &wallet::release_nullifier(&value_at(0)), &[0; 20], DENOM, &w.recipient, &[0; 20], 0);
    assert_eq!(&call[4 + 32..4 + 64], &IMAGE);
    assert_eq!(&call[4 + 64..4 + 96], &sha256(&[&journal]), "the seal is checked for this exit's journal");
    assert!(s["wait"]["seconds"].as_u64().unwrap() > 3500);

    let clock = crate::retry::clock::FakeClock::new(util::now_ms());
    w.eth.lock().unwrap().releasable_at = 1;
    clock.advance_s(crate::delay::RELEASE_DELAY_MAX_S + 3_700);
    assert_eq!(ok(&w.b.send_back_status(id.clone()))["stage"], "releasable");
    let rc = ok(&w.b.send_back_release_code(id.clone()));
    let r = decode_release(rc["release_code"].as_str().unwrap()).unwrap();
    assert_eq!((r.recipient, r.relay_fee, r.denom_index, r.vault), (w.recipient, 0, 0, d.vault));
    assert_eq!(r.nullifier, wallet::release_nullifier(&value_at(0)));
    assert_eq!(hex0x(&r.seal), seal);

    // Nothing asked so far, over every stage up to here, named this release to a server.
    let nf = wallet::release_nullifier(&value_at(0));
    assert!(!w.eth.lock().unwrap().calls.iter().any(|c| c.windows(32).any(|x| x == nf)), "the release number was sent to a server before the release");
    w.eth.lock().unwrap().spent_nullifiers.insert(nf);
    assert_eq!(ok(&w.b.send_back_status(id.clone()))["stage"], "released");
    assert!(!w.eth.lock().unwrap().calls.iter().any(|c| c.windows(32).any(|x| x == nf)));
    let list = ok(&w.b.send_backs());
    assert_eq!(list["send_backs"].as_array().unwrap().len(), 2);
}

/// A private withdrawal's payout: the burned piece joins the send-back path with the same exit, its
/// random wait and its bridge, and is worded as private.
#[test]
fn a_burned_private_withdrawal_can_be_followed_to_its_payout() {
    let mut w = world("exit-follow", "bridge-test-network-v4");
    w.net.0.lock().unwrap().settle_on = true;
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let e = wallet::exit_commitment(&value_at(0), &w.recipient, &[0; 20], DENOM, 0, &cfg);
    let nf = wallet::release_nullifier(&value_at(0));
    let acct = format!("Public/{}", w.acct); // the stand-in wallet knows this one; the piece says private
    let mut plan = json!({ "id": "rdm-1", "symbol": "ETH", "eth_token": eth::addr_hex(&[0; 20]), "eth_to": util::checksum_address(&w.recipient), "exits_possible": true, "wallet": "names", "deployment": d.name,
        "pieces": [{ "denom_index": 0, "denom": DENOM.to_string(), "denom_text": "0.01", "from": acct, "from_kind": "private", "relay_fee": "0", "relay_fee_text": "0", "withdraw_fee": "0",
                     "receive_text": "0.01", "exit_commitment": hex0x(&e), "release_nullifier": hex0x(&nf), "key_index": 0, "burned": false, "request": null }] });
    w.b.store().put_redeem(plan.clone()).unwrap();
    assert_eq!(ok(&w.b.exits())["exits"][0]["can_follow"], false, "not burned yet");
    let early: Value = serde_json::from_str(&w.b.exit_follow("rdm-1-0".into())).unwrap();
    assert!(early["error"].as_str().unwrap().contains("isn't burned"), "{early}");
    assert!(ok(&w.b.send_backs())["send_backs"].as_array().unwrap().is_empty());

    plan["pieces"][0]["burned"] = json!(true);
    plan["pieces"][0]["burn_block"] = json!(10_361);
    w.b.store().put_redeem(plan).unwrap();
    assert_eq!(ok(&w.b.exits())["exits"][0]["can_follow"], true);
    let s = ok(&w.b.exit_follow("rdm-1-0".into()));
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("burned"), Some(10_361)), "{s}");
    assert_eq!(s["privacy"], PRIVATE_LINE);
    let id = s["id"].as_str().unwrap().to_owned();

    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 10));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    // The random wait drawn on the exits list is the one the payout keeps.
    let drawn = ok(&w.b.exits())["exits"][0].clone();
    let after = drawn["release_after"].as_u64().expect("a wait is drawn once the update is there");
    let s = ok(&w.b.exit_follow("rdm-1-0".into()));
    assert_eq!((s["id"].as_str(), s["stage"].as_str()), (Some(id.as_str()), Some("recorded")), "{s}");
    let list = ok(&w.b.exits());
    assert_eq!(list["exits"][0]["send_back"], id.as_str());
    // Nobody learns the link: the proof is made here or not at all.
    for report in [&list["exits"][0]["privacy"], &s["privacy_report"]] {
        assert!(report["stays_private"].to_string().contains("Which burn pays which release"), "{report}");
    }
    assert!(list["exits"][0]["release_after"].as_u64().unwrap() >= after);
    // One wait for both records, also when the payout's own record drew it first.
    let mut mine = w.b.sb_get_pub(&id).unwrap();
    assert_eq!(mine["release_after"], list["exits"][0]["release_after"]);
    mine["release_after"] = json!(after + 7_200);
    mine["release_base"] = json!(mine["release_base"].as_u64().unwrap() + 7_200);
    w.b.sb_put_pub(&mine).unwrap();
    let again = ok(&w.b.exits())["exits"][0].clone();
    assert_eq!(again["release_after"], ok(&w.b.send_back_status(id.clone()))["release_delay"]["ready_at"], "Move and the payout name the same time");
    assert_eq!(ok(&w.b.send_backs())["send_backs"].as_array().unwrap().len(), 1, "followed twice, one record");
    // Without a proof helper there is nothing to hand over: said, not sent.
    let clock = crate::retry::clock::FakeClock::new(util::now_ms());
    w.eth.lock().unwrap().releasable_at = 1;
    clock.advance_s(crate::delay::RELEASE_DELAY_MAX_S + 3_700);
    let c = ok(&w.b.send_back_settle(id.clone(), "{}".into()));
    assert_eq!(c["needs"], "prover", "{c}");
    let stored = std::fs::read_to_string(w.b.data.join("positions.json")).unwrap();
    assert!(!stored.contains(&to_hex(&value_at(0))), "the exit secret is never stored");
}

#[test]
fn a_bridge_that_cannot_release_and_a_code_for_another_vault_are_refused() {
    let mut w = world("refuse", "bridge-test-network-v3");
    let r: Value = serde_json::from_str(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone())).unwrap();
    assert_eq!(r["success"], false);
    assert!(r["error"].as_str().unwrap().contains("destroy"), "{r}");
    let mut w = world("other", "bridge-test-network-v4");
    let other = WithdrawTo { chain_id: 11_155_111, vault: [0x26; 20], recipient: [1; 20], fee_choice: 0 }.encode();
    let c = ok(&w.b.send_back_check(other));
    assert_eq!(c["error"]["code"], "other_vault");
    let bad = ok(&w.b.send_back_check("logoswd1qqqq".into()));
    assert_eq!(bad["ok"], false);
}

#[test]
fn a_fresh_install_waits_while_lez_counts_burns_ethereum_has_not_recorded() {
    let mut w = world("fresh", "bridge-test-network-v4");
    let d = w.b.cfg.deployment.clone();
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    w.net.0.lock().unwrap().accounts.insert(lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED)), json!({ "nonce": 0, "data": { "actor_states": { d.bridge_program.clone(): bytes_json(&config_bytes(&d, 1)) } } }));
    let r: Value = serde_json::from_str(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone())).unwrap();
    assert_eq!(r["success"], false);
    assert!(r["error"].as_str().unwrap().contains("next update"), "{r}");
    // Once Ethereum recorded it (one of this wallet's: index 0), the plan takes index 1.
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &wallet::exit_commitment(&value_at(0), &w.recipient, &[0; 20], DENOM, 0, &cfg));
    {
        let mut x = w.eth.lock().unwrap();
        x.eth_burns = 1;
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 5));
        x.leaves = vec![leaf];
    }
    let p = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!(p["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(1), &w.recipient, &[0; 20], DENOM, 0, &cfg)));
}


#[test]
fn the_names_wallet_signs_the_burn_and_the_relay_sends_it() {
    let mut w = world("partA", "bridge-test-network-v4");
    let d = w.b.cfg.deployment.clone();
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": CHANNEL }, "features": ["relayed_bridge_burn"] }));
    w.net.0.lock().unwrap().burns = true;
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!(plan["burn"]["can_sign"], true, "{plan}");
    let id = plan["id"].as_str().unwrap().to_owned();
    let mut st = w.b.wstate().unwrap();
    st["relay_declared"] = json!({ "programs": [d.bridge_program, d.token_program], "request": null, "proven": true });
    w.b.put_wstate(&st).unwrap();
    stand_in::answer("propose_relayed_call", json!({ "request": "rel-burn-1", "state": "pending" }));
    let s = ok(&w.b.send_back_burn(id.clone(), "{}".into()));
    assert_eq!(s["stage"], "approve", "{s}");
    let proposed = stand_in::asked().into_iter().find(|(m, _)| m == "propose_relayed_call").unwrap().1;
    let call: Value = serde_json::from_str(proposed[1].as_str().unwrap()).unwrap();
    assert_eq!((call["program"].as_str(), call["privacy"].as_str()), (Some(d.token_program.as_str()), Some("bridge_public_burn")));
    // A second press proposes nothing new.
    ok(&w.b.send_back_burn(id.clone(), "{}".into()));
    assert_eq!(stand_in::count("propose_relayed_call"), 1);
    stand_in::answer("request_status", json!({ "state": "done", "transaction": "beef", "hash": "11".repeat(32) }));
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "burning", "{s}");
    assert_eq!(w.net.0.lock().unwrap().relayed, vec!["beef".to_owned()]);
}

#[test]
fn a_burn_sent_any_other_way_is_found_by_its_exit_commitment() {
    let mut w = world("scan", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    assert_eq!(ok(&w.b.send_back_status(id.clone()))["stage"], "planned");
    let d = w.b.cfg.deployment.clone();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 103;
        n.blocks.insert(102, [vec![9u8; 500], e.to_vec(), vec![7u8; 40]].concat());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    // No burn_tx: block scan enters "checking" (burn_check_vault = true) rather than reading balance.
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("checking"), Some(102)), "{s}");
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["burn_check_vault"], true);
}


#[test]
fn an_exit_already_burned_is_never_sent_again() {
    let mut w = world("twice", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 102;
        n.blocks.insert(101, e.to_vec());
    }
    let r: Value = serde_json::from_str(&w.b.send_back_submit(id.clone(), "0xabcd".into())).unwrap();
    assert_eq!(r["success"], false);
    assert!(r["error"].as_str().unwrap().contains("block 101"), "{r}");
    assert!(w.net.0.lock().unwrap().relayed.is_empty(), "nothing handed to the relay");
    assert_eq!(ok(&w.b.send_backs())["send_backs"][0]["stage"], "checking");
}


#[test]
fn the_installed_prover_gets_the_secret_on_stdin_and_its_receipt_moves_the_send_back_on() {
    let mut w = world("prover", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let cfg = util::hex32(&w.b.cfg.deployment.cfg_id).unwrap();
    let d = w.b.cfg.deployment.clone();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 102;
        n.blocks.insert(101, e.to_vec());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 5));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    assert_eq!(ok(&w.b.send_back_status(id.clone()))["stage"], "recorded");
    let script = w.b.data.join("fake-prover.sh");
    std::fs::create_dir_all(&w.b.data).unwrap();
    std::fs::write(&script, "#!/bin/sh\nif [ \"$1\" = check ]; then echo '{\"format\":1,\"ok\":true,\"reason\":null}'; exit; fi\nout=''\nfor a in \"$@\"; do [ \"$prev\" = --out ] && out=$a; prev=$a; done\ncat > \"$out/stdin.seen\"\necho \"$@\" > \"$out/argv.seen\"\nprintf r > \"$out/receipt.bin\"\necho 0xab > \"$out/journal.hex\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    ok(&w.b.set_release_prover(json!([script.display().to_string()]).to_string()));
    let p = ok(&w.b.send_back_prove(id.clone()));
    assert_eq!(p["stage"], "proving", "{p}");
    let mut stage = String::new();
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        stage = ok(&w.b.send_back_status(id.clone()))["stage"].as_str().unwrap().to_owned();
        if stage == "proved" {
            break;
        }
    }
    assert_eq!(stage, "proved");
    let dir = w.b.data.join("send-back").join(&id);
    assert_eq!(std::fs::read_to_string(dir.join("stdin.seen")).unwrap(), hex0x(&value_at(0)), "the secret arrives on stdin");
    let argv = std::fs::read_to_string(dir.join("argv.seen")).unwrap();
    assert!(!argv.contains(&to_hex(&value_at(0))), "never on argv");
    assert!(argv.contains(&format!("--image-id {}", hex0x(&IMAGE))) && argv.contains("--prove") && argv.contains("--relay-fee 0"), "{argv}");
    let v = ok(&w.b.send_back_status(id.clone()));
    assert!(v["receipt"]["path"].as_str().unwrap().ends_with("receipt.bin"), "{v}");
}


#[test]
fn a_busy_endpoint_is_waited_out_and_a_scan_resumes_where_it_stopped() {
    let mut w = world("busy", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let d = w.b.cfg.deployment.clone();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 350;
        n.blocks.insert(330, e.to_vec());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
        // Two "slow down" answers within one read's patience: waited out (Retry-After 10 s each).
        n.throttle.insert("getLastBlockId".into(), 1);
        n.throttle.insert("getBlockRange".into(), 2);
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("checking"), Some(330)), "{s}");
    assert_eq!(stand_in::slept(), vec![10_000, 10_000, 10_000]);
    let ranges = w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getBlockRange").count();
    assert_eq!(ranges, 2 + 3, "blocks 101..350 in ranges of 100, the first one asked three times");

    // Longer than a read's patience: a plain busy note, nothing lost, the next poll goes on.
    let retry_clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let mut w = world("busiest", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    w.net.0.lock().unwrap().tip = 350;
    w.net.0.lock().unwrap().throttle.insert("getBlockRange".into(), 3);
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["busy"].as_bool(), s["note"].as_str()), (Some("planned"), Some(true), Some(lez::BUSY_TEXT)), "{s}");
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut n = w.net.0.lock().unwrap();
        n.blocks.insert(330, e.to_vec());
    }
    retry_clock.advance_s(60);
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("checking"), Some(330)), "the next poll goes on: {s}");
}

#[test]
fn the_relays_info_is_read_once_a_minute() {
    let mut w = world("relayinfo", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    ok(&w.b.send_back_build(id.clone()));
    ok(&w.b.send_back_build(id.clone()));
    assert_eq!(w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "bridge_relayInfo").count(), 1);
}


/// A send-back recorded on Ethereum (leaf 0), with no prover set.
fn recorded(name: &str, settle_on: bool) -> (World, String) {
    let mut w = world(name, "bridge-test-network-v4");
    w.net.0.lock().unwrap().settle_on = settle_on;
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let cfg = util::hex32(&w.b.cfg.deployment.cfg_id).unwrap();
    let d = w.b.cfg.deployment.clone();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 102;
        n.blocks.insert(101, e.to_vec());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 5));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    assert_eq!(ok(&w.b.send_back_status(id.clone()))["stage"], "recorded");
    (w, id)
}

fn all_files(d: &std::path::Path, out: &mut String) {
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        if e.path().is_dir() { all_files(&e.path(), out) } else { out.push_str(&String::from_utf8_lossy(&std::fs::read(e.path()).unwrap_or_default())) }
    }
}

/// Everything this world sent (LEZ, relay and payout service whole; Ethereum calldata; the wallet), and every file kept.
fn left_the_app(w: &World) -> String {
    let mut out = w.net.0.lock().unwrap().sent.join("\n");
    for c in &w.eth.lock().unwrap().calls { out.push('\n'); out.push_str(&to_hex(c)); }
    for (m, p) in stand_in::asked() { out.push_str(&format!("\n{m} {p}")); }
    all_files(&w.b.data, &mut out);
    out
}

/// The secret in every form a request could carry it: hex, upper case, the first half, a JSON byte list, base64.
fn assert_no_secret(where_: &str, all: &str) {
    let k = value_at(0);
    let hex = to_hex(&k);
    let list = k.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(",");
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b64: String = k.chunks(3).take(10).flat_map(|c| { let n = u32::from(c[0]) << 16 | u32::from(c[1]) << 8 | u32::from(c[2]); [18, 12, 6, 0].map(|s| A[(n >> s & 63) as usize] as char) }).collect();
    let low = all.to_lowercase();
    assert!(!low.contains(&hex) && !low.contains(&hex[..32]) && !low.contains(&hex[32..]), "{where_}: the exit secret left in hex");
    assert!(!all.replace(' ', "").contains(&list) && !all.contains(&b64), "{where_}: the exit secret left in another form");
}

/// MUST: the exit secret never leaves this computer, whatever is asked, set or answered.
#[test]
fn no_request_and_no_file_ever_carries_the_exit_secret() {
    // The check itself works: it finds the secret where one is put.
    for planted in [hex0x(&value_at(0)), json!(value_at(0).to_vec()).to_string(), to_hex(&value_at(0)).to_uppercase()] {
        assert!(std::panic::catch_unwind(|| assert_no_secret("planted", &planted)).is_err(), "{planted}");
    }
    // No helper, a service that is open: every option there ever was still sends nothing.
    let (mut w, id) = recorded("never-sent", true);
    for o in ["{}", "{\"consent\":true}", "{\"consent\":true,\"claim_early\":true,\"confirm_weaker\":true}"] {
        let _ = w.b.send_back_settle(id.clone(), o.into());
    }
    let n = ok(&w.b.send_back_settle(id.clone(), "{\"consent\":true,\"claim_early\":true,\"confirm_weaker\":true}".into()));
    assert_eq!((n["needs"].as_str(), n["message"].as_str()), (Some("prover"), Some(NO_HELPER)), "{n}");
    assert_eq!(ok(&w.b.send_back_prove(id.clone()))["needs"], "prover");
    assert!(w.net.0.lock().unwrap().settled.is_empty(), "nothing was handed over");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!((plan["settle_offer"]["available"].as_bool(), plan["settle_offer"]["helper"].as_bool()), (Some(true), Some(false)), "{plan}");
    assert!(plan["settle_offer"].get("consent_needed").is_none(), "nothing to agree to any more");
    let all = left_the_app(&w);
    assert!(all.contains("bridge_settleInfo") && all.contains("exit_commitment"), "the requests and the files were read");
    assert_no_secret("without a helper", &all);

    // With a helper: it gets the secret on its stdin, here; the service gets proof and journal, and nothing else.
    let script = w.b.data.join("helper.sh");
    let journal = hex0x(&{ let r = w.b.sb_get_pub(&id).unwrap(); let h = |k: &str| util::hex32(r[k].as_str().unwrap()).unwrap();
        release_journal(&util::hex32(&w.b.cfg.deployment.cfg_id).unwrap(), &h("root"), &h("release_nullifier"), &[0; 20], DENOM, &w.recipient, &[0; 20], 0) });
    std::fs::write(&script, format!("#!/bin/sh\nif [ \"$1\" = check ]; then echo '{{\"format\":1,\"ok\":true,\"reason\":null}}'; exit; fi\nfor a in \"$@\"; do [ \"$prev\" = --out ] && out=$a; prev=$a; done\nwc -c > \"$out/stdin.len\"\necho {journal} > \"$out/journal.hex\"\nprintf %01500d 7 > \"$out/receipt.bin\"\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    ok(&w.b.set_release_prover(json!([script.display().to_string()]).to_string()));
    ok(&w.b.send_back_prove(id.clone()));
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if ok(&w.b.send_back_status(id.clone()))["stage"] == "proved" { break; }
    }
    let dir = w.b.data.join("send-back").join(&id);
    assert_eq!(std::fs::read_to_string(dir.join("stdin.len")).unwrap().trim(), "66", "the helper did get it");
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued", "text": "Waiting its turn." });
    let s = ok(&w.b.send_back_settle(id.clone(), "{\"consent\":true,\"claim_early\":true,\"confirm_weaker\":true}".into()));
    assert_eq!(s["settle"]["stage"], "queued", "{s}");
    let sent = w.net.0.lock().unwrap().settled.clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0], json!({ "vault": eth::addr_hex(&w.b.cfg.deployment.vault), "receipt_hex": to_hex(format!("{:01500}", 7).as_bytes()), "journal_hex": journal.trim_start_matches("0x") }), "proof and public values, no other field");
    assert_no_secret("with a helper", &left_the_app(&w));

    // A proof whose public values are not this release's (a broken helper) is not sent either.
    let (mut w, id) = recorded("never-sent-odd", true);
    w.b.test_receipt(&id);
    std::fs::write(w.b.data.join("send-back").join(&id).join("journal.hex"), hex0x(&value_at(0))).unwrap();
    let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), "{\"claim_early\":true,\"confirm_weaker\":true}".into())).unwrap();
    assert!(r["error"].as_str().unwrap().contains("not for this send-back"), "{r}");
    assert!(w.net.0.lock().unwrap().settled.is_empty());
    assert_no_secret("a broken helper", &w.net.0.lock().unwrap().sent.join("\n"));
}

/// The payout service is asked at its own address; the LEZ endpoint never sees a payout call.
#[test]
fn the_payout_service_has_its_own_address() {
    use std::io::{Read, Write};
    fn serve(reply: String) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        std::thread::spawn(move || for c in l.incoming().flatten() {
            let mut c = c;
            let _ = c.set_read_timeout(Some(std::time::Duration::from_millis(300)));
            let (mut b, mut buf) = (Vec::new(), [0u8; 4096]);
            while let Ok(n) = c.read(&mut buf) { if n == 0 { break; } b.extend(&buf[..n]); if b.ends_with(b"}") { break; } }
            g.lock().unwrap().push(String::from_utf8_lossy(&b).into_owned());
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
        });
        (url, got)
    }
    let (lez_url, lez_got) = serve(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#.into());
    let (pay_url, pay_got) = serve(json!({ "jsonrpc": "2.0", "id": 1, "result": payout_info(true, &IMAGE) }).to_string());
    let mut w = world("payout-address", "bridge-test-network-v5");
    w.b.relayed.rpc_override = None;
    let mut d = w.b.cfg.deployment.clone();
    d.lez_rpc = lez_url.clone();
    d.settle_rpc = String::new();
    // None set: said, and the LEZ endpoint is not tried in its place.
    assert_eq!(w.b.payout_url(&d), None);
    assert_eq!(w.b.payout_before_burn(&d).0["service"], false);
    assert!(lez_got.lock().unwrap().is_empty(), "{lez_got:?}");
    // The deployment's own, then the person's setting over it.
    d.settle_rpc = pay_url.clone();
    assert_eq!(config::Deployment::from_json(&d.to_json()).unwrap().settle_rpc, pay_url, "kept in the config");
    assert_eq!(w.b.payout_before_burn(&d).0["service"], true);
    assert!(pay_got.lock().unwrap()[0].contains("bridge_settleInfo") && lez_got.lock().unwrap().is_empty());
    let set = ok(&w.b.set_payout_service("https://payout.example/".into()));
    assert_eq!(set["in_use"], "https://payout.example/", "{set}");
    assert_eq!(config::Config::load(&w.b.data).settle_rpc, "https://payout.example/");
    assert_eq!(w.b.payout_url(&d).as_deref(), Some("https://payout.example/"));
    assert!(w.b.set_payout_service("payout.example".into()).contains("must start with http"));
    ok(&w.b.set_payout_service("".into()));
    assert_eq!(w.b.payout_url(&d), Some(pay_url));
    // An added bridge whose code says its endpoint settles keeps working from the code alone.
    d.settle_rpc = String::new();
    d.bridge = json!({ "added": true, "settle": true });
    assert_eq!(w.b.payout_url(&d), Some(lez_url));
    d.bridge = json!({ "added": true, "settle": false });
    assert_eq!(w.b.payout_url(&d), None);
}

/// The helper that ships inside the package: found beside the library, asked whether it fits this bridge's
/// release image, and used without any setting.
#[cfg(unix)]
#[test]
fn the_helper_inside_the_package_is_found_and_checked_against_the_bridge() {
    use std::os::unix::fs::PermissionsExt;
    let install = |w: &mut World, name: &str, answer: &str| {
        let dir = w.b.data.join(name);
        std::fs::create_dir_all(dir.join("release-prover")).unwrap();
        let p = dir.join("release-prover/release-prover.sh");
        std::fs::write(&p, format!("#!/bin/sh\necho \"$@\" >> {0}/asked\nif [ \"$1\" = check ]; then echo '{answer}'; exit 0; fi\nfor a in \"$@\"; do [ \"$prev\" = --out ] && out=$a; prev=$a; done\ncat > /dev/null\necho 0x00 > $out/journal.hex\necho proof > $out/receipt.bin\n", dir.display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        w.b.relayed.helper_dir = Some(dir.clone());
        dir
    };
    let (mut w, id) = recorded("bundled-helper", true);
    assert!(!w.b.helper_here(), "nothing beside the test program");
    // One made for another bridge: its own sentence, and nothing is started with the secret.
    let other = install(&mut w, "old", r#"{"format":1,"ok":false,"image":"0x11","bridge":"v8","reason":"It is made for bridge v8."}"#);
    let n = ok(&w.b.send_back_prove(id.clone()));
    assert!(n["needs"] == "prover" && n["message"].as_str().unwrap().contains("made for bridge v8"), "{n}");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!(plan["settle_offer"]["helper"], false, "{plan}");
    assert!(plan["settle_offer"]["helper_reason"].as_str().unwrap().contains("made for bridge v8"), "{plan}");
    assert!(!std::fs::read_to_string(other.join("asked")).unwrap().contains("--secret-file"));
    // An answer of another format is not guessed at.
    install(&mut w, "odd", r#"{"format":2,"ok":true}"#);
    assert!(ok(&w.b.send_back_prove(id.clone()))["message"].as_str().unwrap().contains("Update LEZ Bridge"));
    // The right one runs as it is, and is asked with the vault's image.
    let good = install(&mut w, "good", r#"{"format":1,"ok":true,"image":"0x22","bridge":"v9","reason":null}"#);
    assert_eq!(ok(&w.b.config())["helper_here"], true);
    assert_eq!(ok(&w.b.send_back_prove(id.clone()))["stage"], "proving");
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if ok(&w.b.send_back_status(id.clone()))["stage"] == "proved" { break; }
    }
    let asked = std::fs::read_to_string(good.join("asked")).unwrap();
    assert!(asked.starts_with(&format!("check --image-id {} --verifier 3.2.0\n", hex0x(&IMAGE))) && asked.contains("--prove --verifier 3.2.0") && asked.contains("release --secret-file /dev/stdin"), "{asked}");
    assert_no_secret("the helper's command line", &asked);
    assert!(util::library_dir().is_some_and(|d| d.is_dir()), "the loader names this library's folder");
}

/// Not available, handed over once, followed to its release.
#[test]
fn a_payout_is_handed_over_once_and_followed_to_the_release() {
    let (mut w, id) = recorded("settle-off", false);
    w.b.test_receipt(&id);
    let early = "{\"claim_early\":true,\"confirm_weaker\":true}".to_owned();
    let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), early.clone())).unwrap();
    assert!(r["error"].as_str().unwrap().contains("not set up yet"), "{r}");
    let (mut w, id) = recorded("settle-on", true);
    w.b.test_receipt(&id);
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued", "text": "Waiting its turn on the bridge's machine." });
    ok(&w.b.send_back_settle(id.clone(), early));
    // A second press hands nothing over again.
    ok(&w.b.send_back_settle(id.clone(), "{}".into()));
    assert_eq!(w.net.0.lock().unwrap().settled.len(), 1);
    // send_back_status follows the service, and its release ends the send-back.
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "wrapping", "text": "Converting the proof for Ethereum (about 7 minutes)." });
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["settle"]["stage"].as_str(), s["settle_id"].as_str().map(|x| x.len())), (Some("wrapping"), Some(66)), "{s}");
    let seal = hex0x(&[withdraw::SELECTOR.to_vec(), vec![9u8; 256]].concat());
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "released", "text": "Released on Ethereum.", "seal": seal, "tx": "0x".to_owned() + &"99".repeat(32), "block": 9 });
    pay_on_ethereum(&w);
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["released_tx"].as_str(), s["seal"].as_bool()), (Some("released"), Some(("0x".to_owned() + &"99".repeat(32)).as_str()), Some(true)), "{s}");
}

#[test]
fn with_a_local_receipt_only_the_receipt_goes_and_a_failure_leaves_the_fallbacks() {
    let (mut w, id) = recorded("settle-receipt", true);
    w.b.test_receipt(&id);
    let journal = std::fs::read_to_string(w.b.data.join("send-back").join(&id).join("journal.hex")).unwrap().trim().trim_start_matches("0x").to_owned();
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued" });
    let early = "{\"claim_early\":true,\"confirm_weaker\":true}".to_owned();
    ok(&w.b.send_back_settle(id.clone(), early.clone()));
    let sent = w.net.0.lock().unwrap().settled[0].clone();
    assert_eq!((sent["receipt_hex"].as_str(), sent["journal_hex"].as_str()), (Some("07".repeat(2_000).as_str()), Some(journal.as_str())));
    assert!(sent.get("exit").is_none(), "no secret when a receipt is here");
    assert!(stand_in::asked().iter().filter(|(m, _)| m == "app_secret").count() <= 2, "no exit secret asked for the settlement");
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "failed", "error": "The Ethereum wrapper failed (run 5)." });
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["settle"]["error"].as_str()), (Some("proved"), Some("The Ethereum wrapper failed (run 5).")), "{s}");
    // After a failure it can be handed over again.
    ok(&w.b.send_back_settle(id.clone(), early));
    assert_eq!(w.net.0.lock().unwrap().settled.len(), 2);
}


#[test]
fn a_settlement_service_gone_or_reset_never_strands_a_send_back() {
    let early = "{\"claim_early\":true,\"confirm_weaker\":true}".to_owned();
    let (mut w, id) = recorded("settle-gone", true);
    w.b.test_receipt(&id);
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "wrapping" });
    ok(&w.b.send_back_settle(id.clone(), early.clone()));
    // Rolled back: the method is no longer served. The chain reads go on; Sepolia's release ends it.
    w.net.0.lock().unwrap().settle_status = json!("unserved");
    let nf = util::hex32(w.b.store().load().unwrap()["send_backs"][0]["release_nullifier"].as_str().unwrap()).unwrap();
    w.eth.lock().unwrap().spent_nullifiers.insert(nf);
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "released", "{s}");
    assert!(s["settle_note"].as_str().unwrap().contains("can't be asked"), "{s}");

    // Reset: the service answers "unknown"; it can be handed over again.
    let (mut w, id) = recorded("settle-reset", true);
    w.b.test_receipt(&id);
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued" });
    ok(&w.b.send_back_settle(id.clone(), early.clone()));
    w.net.0.lock().unwrap().settle_status = json!({ "ok": false, "code": "unknown", "reason": "This service has no payout with that id.", "retry": false });
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["settle"]["stage"], "failed", "{s}");
    assert_eq!(s["settle_offer"]["available"], true);
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued" });
    ok(&w.b.send_back_settle(id.clone(), early));
    assert_eq!(w.net.0.lock().unwrap().settled.len(), 2);
}

/// A helper that fits every bridge and makes nothing.
pub(crate) fn ok_helper(dir: &std::path::Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("ok-helper.sh");
    std::fs::write(&p, "#!/bin/sh\necho '{\"format\":1,\"ok\":true,\"reason\":null}'\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p.display().to_string()
}

/// A helper set by hand is asked like the one in the package: v4's old one, which has no `check` and can leave the
/// secret in a temporary file, never gets a secret for another release program.
#[test]
fn the_old_helper_is_never_started_for_another_bridge() {
    use std::os::unix::fs::PermissionsExt;
    let (mut w, id) = recorded("old-helper", true);
    let (p, log) = (w.b.data.join("release-prover-v4.sh"), w.b.data.join("old-asked"));
    std::fs::create_dir_all(&w.b.data).unwrap();
    std::fs::write(&p, format!("#!/bin/sh\necho \"$@\" >> {}\necho 'Error: unknown argument' >&2\nexit 2\n", log.display())).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    ok(&w.b.set_release_prover(json!([p.display().to_string()]).to_string()));
    let n = ok(&w.b.send_back_prove(id.clone()));
    assert!(n["needs"] == "prover" && n["message"].as_str().unwrap().contains("doesn't understand"), "{n}");
    assert_eq!(w.b.payout_before_burn(&w.b.cfg.deployment.clone()).0["helper"], false, "and that is said before a burn");
    assert_eq!(std::fs::read_to_string(&log).unwrap().trim(), format!("check --image-id {} --verifier 3.2.0", hex0x(&IMAGE)), "asked once, never with a secret");
    // v4's own release program still takes it, unasked.
    w.eth.lock().unwrap().image = Some(util::hex32("0x6bcbd714ca182de91cfb698216662531ae8243fa579bd31b8e48b514df0672a4").unwrap());
    let _ = std::fs::remove_file(&log);
    ok(&w.b.set_release_prover(json!(["/bin/sh", p.display().to_string()]).to_string()));
    assert_eq!(ok(&w.b.send_back_prove(id.clone()))["stage"], "proving");
    for _ in 0..50 {
        if log.exists() { break; }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let asked = std::fs::read_to_string(&log).unwrap();
    assert!(asked.starts_with("release --secret-file /dev/stdin") && !asked.contains("--verifier"), "{asked}");
}

/// The proof needs an Apple chip and macOS 14: everyone else hears it before the burn.
#[test]
fn a_computer_that_cant_make_the_proof_is_told_before_the_burn() {
    use crate::sendback::{computer_refusal, TEST_COMPUTER};
    for v in [Some("14.0"), Some("15.8.5\n"), Some("26.1"), None] {
        assert_eq!(computer_refusal("macos", "aarch64", v), None, "{v:?}");
    }
    for (os, arch, v, what) in [("macos", "aarch64", Some("13.7"), "macOS 13.7."), ("macos", "x86_64", Some("15.1"), "Intel chip"), ("linux", "x86_64", None, "Linux"), ("android", "aarch64", None, "phone")] {
        let t = computer_refusal(os, arch, v).unwrap();
        assert!(t.contains("Apple chip and macOS 14 or later") && t.contains(what), "{t}");
    }
    let (mut w, id) = recorded("wrong-computer", true);
    TEST_COMPUTER.with(|c| *c.borrow_mut() = computer_refusal("linux", "x86_64", None));
    let (p, said) = w.b.payout_before_burn(&w.b.cfg.deployment.clone());
    assert_eq!(p["helper"], false);
    assert!(said[0].contains("a Linux computer") && said[0].contains("before you send anything back"), "{said:?}");
    assert!(ok(&w.b.send_back_prove(id))["message"].as_str().unwrap().contains("a Linux computer"));
    TEST_COMPUTER.with(|c| *c.borrow_mut() = None);
}

#[test]
fn a_wallet_with_the_helper_never_sends_its_secret() {
    let (mut w, id) = recorded("settle-helper", true);
    ok(&w.b.set_release_prover(json!([ok_helper(&w.b.data)]).to_string()));
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!(plan["settle_offer"]["helper"], true);
    let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), "{\"consent\":true,\"claim_early\":true,\"confirm_weaker\":true}".into())).unwrap();
    assert_eq!(r["success"], false);
    assert!(r["error"].as_str().unwrap().contains("make the proof here first"), "{r}");
    assert!(w.net.0.lock().unwrap().settled.is_empty());
}


/// Choosing another bridge (Settings → Bridge) moves nothing in flight: a send-back planned on v4
/// is read, proved and released on v4's vault after v5 is chosen, and a new one goes on v5.
#[test]
fn a_send_back_keeps_its_bridge_when_another_is_chosen() {
    let mut w = world("keeps", "bridge-test-network-v4");
    let v4 = config::builtin("bridge-test-network-v4").unwrap();
    let v5 = config::builtin("bridge-test-network-v5").unwrap();
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    assert_eq!(plan["deployment"]["id"], v4.name);
    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 10_401;
        n.tx_blocks.insert("cd".repeat(32), 10_400);
        let after = json!({ "nonce": 2, "data": { "actor_states": { v4.token_program.clone(): bytes_json(&holding(&v4.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
    }

    // The person chooses v5 for new receives and send-backs.
    let chosen = ok(&w.b.bridge_use(v5.name.clone()));
    assert_eq!(chosen["active"], v5.name);
    assert_eq!(w.b.cfg.deployment.name, v5.name);

    let cfg = util::hex32(&v4.cfg_id).unwrap();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 30));
        x.leaves = vec![leaf];
        x.releasable_at = 1;
        x.seen.clear();
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "recorded", "{s}");
    assert_eq!(s["deployment"]["id"], v4.name, "still v4's");
    assert_eq!(s["deployment"]["current"], false);
    let seen = w.eth.lock().unwrap().seen.clone();
    assert!(!seen.is_empty() && seen.iter().all(|a| *a == v4.vault), "only v4's vault was read: {seen:?}");
    let built = ok(&w.b.send_back_build(id.clone()));
    assert!(built["call"]["accounts"][1]["of"] == v4.bridge_program.as_str(), "the burn still notifies v4's bridge: {built}");
    assert_eq!(built["deployment"], v4.name);
    let seal = hex0x(&[withdraw::SELECTOR.to_vec(), vec![9u8; 256]].concat());
    ok(&w.b.send_back_seal(id.clone(), seal));
    let clock = crate::retry::clock::FakeClock::new(util::now_ms());
    clock.advance_s(crate::delay::RELEASE_DELAY_MAX_S + 10);
    let rc = ok(&w.b.send_back_release_code(id.clone()));
    assert_eq!(decode_release(rc["release_code"].as_str().unwrap()).unwrap().vault, v4.vault, "released from v4's vault");

    // A new send-back goes on v5 (its own vault in the withdraw-to code).
    let code5 = WithdrawTo { chain_id: v5.chain_id, vault: v5.vault, recipient: w.recipient, fee_choice: 0 }.encode();
    assert_eq!(ok(&w.b.send_back_check(w.code.clone()))["error"]["code"], "other_vault", "a v4 code is not for new ones now");
    assert_eq!(ok(&w.b.send_back_check(code5))["ok"], true);
}


/// A pasted Ethereum address (no bridge page) makes the page's own code for this vault: the same
/// words and exit; after the burn is handed over, the address is offered first next time, and can be
/// forgotten. Untyped (unchecksummed) addresses are refused.
#[test]
fn a_pasted_address_is_the_page_s_code_and_is_remembered_after_the_burn() {
    let mut w = world("address", "bridge-test-network-v5");
    // A recipient with letters in it (the world's 0x1111… has none, so no case to check).
    let d = w.b.cfg.deployment.clone();
    w.recipient = [0xab; 20];
    w.code = WithdrawTo { chain_id: d.chain_id, vault: d.vault, recipient: w.recipient, fee_choice: 0 }.encode();
    let addr = util::checksum_address(&w.recipient);
    assert!(addr.chars().any(|c| c.is_ascii_uppercase()) && addr[2..].chars().any(|c| c.is_ascii_lowercase()));
    let by_code = ok(&w.b.send_back_check(w.code.clone()));
    let by_addr = ok(&w.b.send_back_check(format!(" {addr}\n")));
    assert_eq!(by_addr["ok"], true, "{by_addr}");
    assert_eq!((by_addr["route"].as_str(), by_code["route"].as_str()), (Some("address"), Some("code")));
    assert_eq!(by_addr["code"], w.code.as_str(), "the page's code for this address on this vault");
    assert_eq!(by_addr["words_text"], by_code["words_text"]);
    assert_eq!(by_addr["recipient_halves"], json!([&addr[..22], &addr[22..]]));
    assert_eq!(by_addr["address_warning"], "Withdrawals to a wrong address can't be recovered.");
    // Its history, through this module's Sepolia: none read yet (the stand-in fails), then
    // nothing sent and nothing held, then sent from, then holding something. Never a refusal.
    assert_eq!(by_addr["history"], json!({ "checked": false }));
    assert_eq!(by_code["history"], Value::Null, "the code route was checked on the page");
    for (h, sent, bal) in [((0u64, 0u128), 0, "0"), ((3, 0), 3, "0"), ((0, 5_000_000_000_000_000), 0, "5000000000000000")] {
        w.eth.lock().unwrap().history = Some(h);
        let v = ok(&w.b.send_back_check(addr.clone()));
        assert_eq!((v["ok"].as_bool(), v["history"]["checked"].as_bool(), v["history"]["sent"].as_u64(), v["history"]["balance"].as_str()), (Some(true), Some(true), Some(sent), Some(bal)), "{v}");
    }
    assert_eq!(ok(&w.b.send_back_check(addr.clone()))["history"]["balance_text"], "0.005 ETH");
    w.eth.lock().unwrap().history = None;
    let lower = ok(&w.b.send_back_check(addr.to_lowercase()));
    assert_eq!(lower["error"]["code"], "bad_address:no_checksum", "{lower}");
    assert!(lower["error"]["message"].as_str().unwrap().contains("don't type it"));

    assert_eq!(ok(&w.b.send_back_recipients(String::new()))["recipients"], json!([]));
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), addr.clone()));
    assert_eq!(plan["recipient"], addr.as_str(), "{plan}");
    assert_eq!(ok(&w.b.send_back_recipients(w.acct.clone()))["recipients"], json!([]), "not before the burn is handed over");
    let id = plan["id"].as_str().unwrap().to_owned();
    ok(&w.b.send_back_submit(id, "0xabcd".into()));
    let mine = ok(&w.b.send_back_recipients(w.acct.clone()));
    assert_eq!(mine["recipients"][0]["address"], addr.as_str(), "{mine}");
    assert_eq!(mine["recipients"][0]["short"], format!("{}…{}", &addr[..6], &addr[38..]));
    assert_eq!(ok(&w.b.send_back_recipients("someone-else".into()))["recipients"], json!([]));
    // Kept beside an added bridge list, never over it.
    let store: Value = serde_json::from_str(&std::fs::read_to_string(w.b.data.join("bridges.json")).unwrap()).unwrap();
    assert!(store["recipients"].is_array());
    let left = ok(&w.b.send_back_forget(String::new(), addr.clone()));
    assert_eq!(left["recipients"], json!([]));
}

#[test]
fn a_slow_lez_endpoint_halves_send_back_scans_and_keeps_progress_with_plain_note() {
    // 1. Poll whose 100-block read times out and 50-block reads answer finds a burn in the second half.
    let mut w = world("slow-half", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let d = w.b.cfg.deployment.clone();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 200;
        n.timeout_range_over = Some(50);
        n.blocks.insert(175, e.to_vec());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("checking"), Some(175)), "{s}");
    assert_ne!(s["busy"], true, "{s}");
    assert_eq!(s["note"], NO_BURN_TX_NOTE_NO_GATE, "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(101, 200), (101, 150), (151, 200)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 50);
    assert!(stand_in::slept().is_empty(), "transient failures must never sleep");

    // 2. Poll with a transient getLastBlockId keeps the record unchanged (stage and scanned_to) with the plain note.
    let mut w = world("slow-tip", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let before = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(before["scanned_to"], 100);
    w.net.0.lock().unwrap().fail_next.entry("getLastBlockId".into()).or_default().push_back(
        Some(lez::http_transport_problem("https://lez.nameswallet.app/", "timed out")),
    );
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(s["busy"], true, "{s}");
    assert_eq!(s["note"], SLOW_ENDPOINT_NOTE, "{s}");
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0], before, "record must stay unchanged");

    // 3. Poll whose scan reads 101..150 after halving, then times out 3 times at 25 (151..175),
    //    keeps stage, scanned_to = 150, and scan_range = 25 with the plain note and zero sleeps;
    //    next poll resumes at 151 starting with 25-block ranges and finds the burn at 170.
    let retry_clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let mut w = world("slow-stall25", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 250;
        let q = n.fail_next.entry("getBlockRange".into()).or_default();
        // 101..200 times out -> halves to 50; 101..150 succeeds (last = 150);
        // 151..200 times out -> halves to 25; 151..175 times out 3 times -> returns with last = 150.
        q.push_back(Some(lez::http_transport_problem("https://lez.nameswallet.app/", "timed out")));
        q.push_back(None);
        q.push_back(Some(lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 504, None, "")));
        for _ in 0..3 {
            q.push_back(Some(lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 504, None, "")));
        }
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(s["busy"], true, "{s}");
    assert_eq!(s["note"], SLOW_ENDPOINT_NOTE, "{s}");
    let rec = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec["scanned_to"], 150);
    assert_eq!(rec["scan_range"], 25);
    assert_eq!(
        w.net.0.lock().unwrap().ranges_asked,
        vec![(101, 200), (101, 150), (151, 200), (151, 175), (151, 175), (151, 175)]
    );
    assert!(stand_in::slept().is_empty(), "transient failures must never sleep");

    // Next poll resumes at 151 starting from remembered scan_range 25 and finds the burn at 170;
    // because all reads came back in under 3 s, scan_range doubles to 50.
    retry_clock.advance_s(60);
    let d3 = w.b.cfg.deployment.clone();
    {
        let mut n = w.net.0.lock().unwrap();
        n.ranges_asked.clear();
        n.blocks.insert(170, e.to_vec());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d3.token_program.clone(): bytes_json(&holding(&d3.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("checking"), Some(170)), "{s}");
    assert_ne!(s["busy"], true, "{s}");
    assert_eq!(s["note"], NO_BURN_TX_NOTE_NO_GATE, "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(151, 175)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 50);

    // 4. sb_seen (before a send) on a transient failure refuses with the same plain note.
    let mut w = world("slow-seen", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    w.net.0.lock().unwrap().fail_next.entry("getLastBlockId".into()).or_default().push_back(
        Some(lez::http_transport_problem("https://lez.nameswallet.app/", "timed out")),
    );
    let r: Value = serde_json::from_str(&w.b.send_back_submit(id.clone(), "0xabcd".into())).unwrap();
    assert_eq!(r["success"], false, "{r}");
    assert_eq!(r["error"], SLOW_ENDPOINT_NOTE, "{r}");
    assert!(w.net.0.lock().unwrap().relayed.is_empty());

    // 5. HTTP 400 is still a real failure immediately (not the slow-endpoint note, no retries/sleeps),
    //    and reports plain text without leaking the raw URL or HTTP status code (R33 item 11).
    let mut w = world("http400", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    w.net.0.lock().unwrap().tip = 200;
    w.net.0.lock().unwrap().fail_next.entry("getBlockRange".into()).or_default().push_back(
        Some(lez::http_status_problem("https://lez.nameswallet.app/", "getBlockRange", 400, None, r#"{"error":{"message":"bad range"}}"#)),
    );
    let r: Value = serde_json::from_str(&w.b.send_back_submit(id.clone(), "0xabcd".into())).unwrap();
    assert_eq!(r["success"], false, "{r}");
    let r_err = r["error"].as_str().unwrap();
    assert!(r_err.contains("refused"), "{r}");
    assert!(!crate::retry::has_raw_error_details(r_err), "4xx error must be plain text: {r}");
    assert_ne!(r_err, SLOW_ENDPOINT_NOTE);
    assert!(stand_in::slept().is_empty());

    // And in send_back_status, HTTP 400 stays non-busy, plain text, no retries.
    w.net.0.lock().unwrap().fail_next.entry("getLastBlockId".into()).or_default().push_back(
        Some(lez::http_status_problem("https://lez.nameswallet.app/", "getLastBlockId", 400, None, r#"{"error":{"message":"bad request"}}"#)),
    );
    let s = ok(&w.b.send_back_status(id));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(s["busy"], false, "{s}");
    let s_note = s["note"].as_str().unwrap();
    assert!(s_note.contains("refused"), "{s}");
    assert!(!crate::retry::has_raw_error_details(s_note), "4xx note must be plain text: {s}");
    assert_ne!(s_note, SLOW_ENDPOINT_NOTE);
    assert!(stand_in::slept().is_empty());
}

#[test]
fn send_back_scan_stays_within_budget_remembers_scan_range_and_recovers_on_fast_polls() {
    // 1. A stand-in that times out every read: one send_back_status call returns within SCAN_BUDGET_MS
    //    with the slow note, scanned_to unchanged, scan_range = 25 in the record, and zero sleeps.
    let retry_clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let mut w = world("budget-timeout-all", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 300;
        n.timeout_range_over = Some(0);
        n.timeout_delay_ms = 17_500;
    }
    let t0 = wallet::clock::now_ms();
    let s = ok(&w.b.send_back_status(id.clone()));
    let elapsed = wallet::clock::now_ms().saturating_sub(t0);
    assert!(elapsed <= lez::SCAN_BUDGET_MS, "poll must finish within budget, got {elapsed} ms");
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(s["busy"], true, "{s}");
    assert_eq!(s["note"], SLOW_ENDPOINT_NOTE, "{s}");
    let rec = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec["scanned_to"], 100, "scanned_to must stay unchanged");
    assert_eq!(rec["scan_range"], 25, "record must keep lowered scan_range");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(101, 200), (101, 150)]);
    assert!(stand_in::slept().is_empty(), "transient failures must never sleep");

    // Next poll starts from remembered scan_range 25 (does not repeat 100-block timeouts).
    retry_clock.advance_s(60);
    w.net.0.lock().unwrap().ranges_asked.clear();
    let t1 = wallet::clock::now_ms();
    let s = ok(&w.b.send_back_status(id.clone()));
    let elapsed2 = wallet::clock::now_ms().saturating_sub(t1);
    assert!(elapsed2 <= lez::SCAN_BUDGET_MS, "second poll must also stay within budget, got {elapsed2} ms");
    assert_eq!(s["busy"], true, "{s}");
    assert_eq!(s["note"], SLOW_ENDPOINT_NOTE, "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(101, 125), (101, 125)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 25);
    assert!(stand_in::slept().is_empty());

    // 2. A stand-in that times out on 100-block reads (30 s) and answers 50-block reads quickly (1 s):
    //    first poll finds a burn in the second half within the 35 s budget and keeps scan_range = 50.
    let mut w = world("half-find-budget", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let d2 = w.b.cfg.deployment.clone();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 200;
        n.timeout_range_over = Some(50);
        n.timeout_delay_ms = 30_000;
        n.range_delay_ms = 1_000;
        n.blocks.insert(175, e.to_vec());
        let after = json!({ "nonce": 2, "data": { "actor_states": { d2.token_program.clone(): bytes_json(&holding(&d2.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
    }
    let t0 = wallet::clock::now_ms();
    let s = ok(&w.b.send_back_status(id));
    let elapsed = wallet::clock::now_ms().saturating_sub(t0);
    assert_eq!(elapsed, 32_000);
    assert!(elapsed <= lez::SCAN_BUDGET_MS);
    assert_eq!((s["stage"].as_str(), s["burn_block"].as_u64()), (Some("checking"), Some(175)), "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(101, 200), (101, 150), (151, 200)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 50);
    assert!(stand_in::slept().is_empty());

    // 3. Recovery across polls: first poll halves 100 -> 50 and keeps 50; a slow (>= 3 s) poll keeps 50;
    //    a fast (< 3 s) poll doubles 50 -> 100; the following poll starts at 100.
    let mut w = world("half-recover", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 200;
        n.timeout_range_over = Some(50);
        n.timeout_delay_ms = 10_000;
        n.range_delay_ms = 500;
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(101, 200), (101, 150), (151, 200)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scanned_to"], 200);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 50);
    assert!(stand_in::slept().is_empty());

    // Poll with slow reply (3 000 ms, not under 3 s): starts at 50 and stays at 50.
    {
        let mut n = w.net.0.lock().unwrap();
        n.ranges_asked.clear();
        n.timeout_range_over = None;
        n.range_delay_ms = lez::SCAN_FAST_READ_MS;
        n.tip = 250;
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(201, 250)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 50);

    // Poll with fast replies (< 3 s): starts at 50 and doubles back to 100.
    {
        let mut n = w.net.0.lock().unwrap();
        n.ranges_asked.clear();
        n.range_delay_ms = 500;
        n.tip = 300;
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(251, 300)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 100);

    // Next poll uses 100 again.
    {
        let mut n = w.net.0.lock().unwrap();
        n.ranges_asked.clear();
        n.tip = 400;
    }
    let s = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s["stage"], "planned", "{s}");
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(301, 400)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 100);
    assert!(stand_in::slept().is_empty());

    // 4. Old record without scan_range behaves as today (starts at 100), and a corrupted low
    //    scan_range (< 25) is clamped to 25.
    {
        let store = w.b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0].as_object_mut().unwrap().remove("scan_range");
        store.save(&all).unwrap();
        let mut n = w.net.0.lock().unwrap();
        n.ranges_asked.clear();
        n.tip = 500;
    }
    ok(&w.b.send_back_status(id.clone()));
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(401, 500)]);

    {
        let store = w.b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["scan_range"] = json!(5);
        store.save(&all).unwrap();
        let mut n = w.net.0.lock().unwrap();
        n.ranges_asked.clear();
        n.range_delay_ms = lez::SCAN_FAST_READ_MS;
        n.tip = 525;
    }
    ok(&w.b.send_back_status(id));
    assert_eq!(w.net.0.lock().unwrap().ranges_asked, vec![(501, 525)]);
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["scan_range"], 25);
    assert!(stand_in::slept().is_empty());
}

#[test]
fn send_back_refuses_u64_max_tip_and_out_of_range_scanned_to_without_overflow() {
    let mut w = world("m3-sendback-max", "bridge-test-network-v4");
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();

    // 1. Out-of-range getLastBlockId (u64::MAX - 1_000_000 and u64::MAX) is a real error (busy: false).
    for bad_tip in [lez::MAX_BLOCK_HEIGHT, u64::MAX] {
        w.net.0.lock().unwrap().tip = bad_tip;
        let st = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(st["busy"], false, "tip {bad_tip} must not be transient: {st}");
        assert!(st["note"].as_str().unwrap_or("").contains("out-of-range"), "{st}");

        let sub: Value = serde_json::from_str(&w.b.send_back_submit(id.clone(), "0xabcd".into())).unwrap();
        assert_eq!(sub["success"], false, "{sub}");
        assert!(sub["error"].as_str().unwrap_or("").contains("out-of-range"), "{sub}");
        assert!(w.net.0.lock().unwrap().relayed.is_empty());
    }

    // 2. A stored record with scanned_to == u64::MAX fails cleanly without overflowing.
    w.net.0.lock().unwrap().tip = 200;
    {
        let store = w.b.store();
        let mut all = store.load().unwrap();
        all["send_backs"][0]["scanned_to"] = json!(u64::MAX);
        store.save(&all).unwrap();
    }
    let st = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(st["busy"], false, "{st}");
    assert!(st["note"].as_str().unwrap_or("").contains("out-of-range"), "{st}");

    let sub: Value = serde_json::from_str(&w.b.send_back_submit(id, "0xabcd".into())).unwrap();
    assert_eq!(sub["success"], false, "{sub}");
    assert!(sub["error"].as_str().unwrap_or("").contains("out-of-range"), "{sub}");
}

#[test]
fn r34_item9_sendback_settle_normal_path_with_delay_past_ready_at() {
    let clock = crate::retry::clock::FakeClock::new(1_750_400_000_000);
    let (mut w, id) = recorded("r34-sb-norm", true);
    let st = ok(&w.b.send_back_status(id.clone()));
    let ready_at = st["release_after"].as_u64().expect("release_after drawn");

    // Before ready_at: refused without claim_early.
    w.b.test_receipt(&id);
    let e_early: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), "{}".into())).unwrap();
    assert_eq!(e_early["success"], false);
    assert!(e_early["error"].as_str().unwrap().contains("random privacy delay"));

    // Advance FakeClock past ready_at: normal settlement succeeds with no option at all.
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued", "text": "Waiting its turn on the bridge's machine." });
    let s = ok(&w.b.send_back_settle(id.clone(), "{}".into()));
    assert_eq!(s["settle"]["stage"], "queued", "{s}");
    assert_eq!(s["claim_early_override"], false);
    assert!(w.b.store().load().unwrap()["send_backs"][0]["claim_early"].is_null());

    // Finish to released.
    let seal = hex0x(&[withdraw::SELECTOR.to_vec(), vec![9u8; 256]].concat());
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "released", "text": "Released on Ethereum.", "seal": seal, "tx": "0x".to_owned() + &"99".repeat(32), "block": 12 });
    pay_on_ethereum(&w);
    let done = ok(&w.b.send_back_status(id));
    assert_eq!(done["stage"], "released", "{done}");
}

#[test]
fn r38_item2_reverted_burn_in_block_marks_reverted_and_allows_new_burn() {
    let mut w = world("r38-reverted", "bridge-test-network-v4");
    w.eth.lock().unwrap().checkpoint_tip_id = Some(100);
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let tx_hash = "cd".repeat(32);

    // Submit the signed burn.
    let s0 = ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    assert_eq!(s0["stage"], "burning", "{s0}");

    // Burn is included in block 110, receipt is still null on first poll -> stays "checking".
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 110;
        n.tx_blocks.insert(tx_hash.clone(), 110);
        n.tx_receipts.insert(tx_hash.clone(), Value::Null);
        n.blocks.insert(110, e.to_vec());
    }
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "checking", "null receipt must stay checking: {s1}");
    assert_eq!(s1["burn_block"], 110);
    let txt = s1["text"].as_str().unwrap_or("");
    assert!(txt.contains("block 110") && txt.to_ascii_lowercase().contains("checking its result"), "{s1}");
    assert!(!txt.to_ascii_lowercase().contains("balance"), "{s1}");

    // While checking, a duplicate submit is refused (not saying "burned already").
    let dup: Value = serde_json::from_str(&w.b.send_back_submit(id.clone(), "0xbeef".into())).unwrap();
    assert_eq!(dup["success"], false, "{dup}");
    assert!(!dup["error"].as_str().unwrap_or("").contains("burned already"), "{dup}");

    // Receipt arrives with success: false -> marks reverted (final).
    w.net.0.lock().unwrap().tx_receipts.insert(tx_hash, json!({ "success": false, "fee": { "gas_exec": 50 } }));
    let s2 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s2["stage"], "reverted", "reverted burn must enter reverted stage: {s2}");
    assert_eq!(
        s2["text"],
        "The burn was included but did not apply: nothing was burned, your tokens are still in your account. Start a new send-back."
    );

    // Starting a new send-back is allowed.
    let plan2 = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    assert_eq!(plan2["stage"], "planned");

    // Retrying the reverted send-back ("Try again") is refused: a new send-back is needed.
    w.net.0.lock().unwrap().tx_blocks.clear();
    let retry_sub: Value = serde_json::from_str(&w.b.send_back_submit(id.clone(), "0xbeef".into())).unwrap();
    assert_eq!(retry_sub["success"], false, "reverted burn must refuse retry: {retry_sub}");
    assert!(retry_sub["error"].as_str().unwrap_or("").contains("Start a new send-back"), "{retry_sub}");
    let retry_burn: Value = serde_json::from_str(&w.b.send_back_burn(id.clone(), "{}".into())).unwrap();
    assert_eq!(retry_burn["success"], false, "reverted burn must refuse send_back_burn: {retry_burn}");
    assert!(retry_burn["error"].as_str().unwrap_or("").contains("Start a new send-back"), "{retry_burn}");
    assert_eq!(w.net.0.lock().unwrap().relayed.len(), 1);
    let still_rev = ok(&w.b.send_back_status(id));
    assert_eq!(still_rev["stage"], "reverted", "{still_rev}");

    // Also test the scan_blocks-only path (burn found via block bytes with no burn_tx):
    // enters "checking" with burn_check_vault=true, then settles "reverted" once committee gate passes block 114.
    let id2 = plan2["id"].as_str().unwrap().to_owned();
    let e2 = util::hex32(plan2["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 115;
        n.blocks.insert(114, [vec![1u8; 32], e2.to_vec()].concat());
    }
    w.eth.lock().unwrap().checkpoint_tip_id = Some(115);
    let s3 = ok(&w.b.send_back_status(id2));
    assert_eq!(s3["stage"], "reverted", "scan_blocks reverted burn must settle reverted via gate: {s3}");
    assert_eq!(
        s3["text"],
        "The burn was included but did not apply: nothing was burned, your tokens are still in your account. Start a new send-back."
    );
}

#[test]
fn r38_item2_applied_burn_decides_burned_from_receipt() {
    let mut w = world("r38-applied", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    let s0 = ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    assert_eq!(s0["stage"], "burning", "{s0}");

    // Burn lands in block 120 with receipt success: true -> immediately "burned" (no balance read needed).
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 120;
        n.tx_blocks.insert(tx_hash.clone(), 120);
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 80 } }));
    }
    let s2 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s2["stage"].as_str(), s2["burn_block"].as_u64()), (Some("burned"), Some(120)), "{s2}");

    // Once burned, a second submit is refused as "burned already".
    let dup: Value = serde_json::from_str(&w.b.send_back_submit(id, "0xbeef".into())).unwrap();
    assert_eq!(dup["success"], false);
    assert!(dup["error"].as_str().unwrap_or("").contains("burned already"), "{dup}");
}

#[test]
fn r38_item2_null_receipt_falls_back_to_vault_update_or_gate() {
    let mut w = world("r38-other-act", "bridge-test-network-v4");
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let acct = format!("Public/{}", w.acct);
    let tx_hash = "cd".repeat(32);

    // Enable committee gate (L1SigGate) on FakeEth so vault updates report checkpointTipId().
    w.eth.lock().unwrap().checkpoint_tip_id = Some(190);

    // Case A: receipt is null and burn reverted -> stays "checking" until a vault update covers
    // blocks past burn_block without this exit's leaf -> transitions to "reverted".
    let plan_a = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), w.code.clone()));
    let id_a = plan_a["id"].as_str().unwrap().to_owned();
    ok(&w.b.send_back_submit(id_a.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 201;
        n.tx_blocks.insert(tx_hash.clone(), 200);
        n.tx_receipts.insert(tx_hash.clone(), Value::Null);
    }
    let sa1 = ok(&w.b.send_back_status(id_a.clone()));
    assert_eq!(sa1["stage"], "checking", "null receipt must stay checking: {sa1}");
    assert!(sa1["text"].as_str().unwrap_or("").contains("block 200"), "{sa1}");
    assert!(!sa1["text"].as_str().unwrap_or("").to_ascii_lowercase().contains("balance"), "{sa1}");

    // Vault update covers LEZ block 205 (past burn_block 200) with only an unrelated exit leaf.
    let other_leaf = [0x99u8; 32];
    {
        let mut x = w.eth.lock().unwrap();
        x.checkpoint_tip_id = Some(205);
        x.logs.push(update_log(0, &[other_leaf], &[other_leaf], BASE + 10));
        x.leaves = vec![other_leaf];
    }
    let sa2 = ok(&w.b.send_back_status(id_a.clone()));
    assert_eq!(sa2["stage"], "reverted", "vault update past burn_block without our leaf must mark reverted: {sa2}");
    assert_eq!(
        sa2["text"],
        "The burn was included but did not apply: nothing was burned, your tokens are still in your account. Start a new send-back."
    );
    // Reverted burn is final: retrying the same exit refuses and tells the user to start a new send-back.
    w.net.0.lock().unwrap().tx_blocks.clear();
    let retry_a: Value = serde_json::from_str(&w.b.send_back_submit(id_a.clone(), "0xbeef".into())).unwrap();
    assert_eq!(retry_a["success"], false, "{retry_a}");
    assert!(retry_a["error"].as_str().unwrap_or("").contains("Start a new send-back"), "{retry_a}");
    assert_eq!(ok(&w.b.send_back_status(id_a))["stage"], "reverted");

    // Case B: receipt is null while burn applied -> stays "checking" until vault update includes
    // leaf_b -> transitions directly to "recorded".
    {
        let mut n = w.net.0.lock().unwrap();
        n.tx_blocks.clear();
        n.tx_receipts.clear();
    }
    let plan_b = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id_b = plan_b["id"].as_str().unwrap().to_owned();
    let e_b = util::hex32(plan_b["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf_b = exit_leaf(&cfg, &[0; 20], DENOM, &e_b);
    ok(&w.b.send_back_submit(id_b.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 211;
        n.tx_blocks.insert(tx_hash.clone(), 210);
        n.tx_receipts.insert(tx_hash, Value::Null);
    }
    let sb1 = ok(&w.b.send_back_status(id_b.clone()));
    assert_eq!(sb1["stage"], "checking", "null receipt must stay checking: {sb1}");

    // Vault update covers LEZ block 215 AND includes leaf_b -> transitions directly to "recorded"!
    {
        let mut x = w.eth.lock().unwrap();
        x.checkpoint_tip_id = Some(215);
        x.logs.push(update_log(1, &[other_leaf, leaf_b], &[leaf_b], BASE + 20));
        x.leaves = vec![other_leaf, leaf_b];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    let sb2 = ok(&w.b.send_back_status(id_b));
    assert_eq!((sb2["stage"].as_str(), sb2["leaf_index"].as_u64()), (Some("recorded"), Some(1)), "{sb2}");
}

#[test]
fn r39_item1_reverted_send_back_is_final_clears_ambiguous_and_new_plan_takes_next_index() {
    let mut w = world("r39-reverted-final", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let plan1 = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), w.code.clone()));
    let id1 = plan1["id"].as_str().unwrap().to_owned();
    let e1 = util::hex32(plan1["exit_commitment"].as_str().unwrap()).unwrap();

    // Ambiguous post (HTTP 500) sets burn_may_have_posted + burn_had_ambiguous + burn_ambiguous_rounds.
    w.net
        .0
        .lock()
        .unwrap()
        .fail_next
        .entry("bridge_relayBurn".into())
        .or_default()
        .push_back(Some(Problem {
            code: "http_500",
            message: "bridge_relayBurn failed with HTTP 500".into(),
            retry_after: None,
            transient: true,
            not_sent: false,
            http_status: Some(500),
            unreadable_reply: false,
            rpc_code: None,
            json_body: false,
        }));
    let amb: Value = serde_json::from_str(&w.b.send_back_submit(id1.clone(), "0xabcd".into())).unwrap();
    assert_eq!(amb["success"], false, "{amb}");
    let rec_amb = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec_amb["burn_may_have_posted"], true, "{rec_amb}");
    assert_eq!(rec_amb["burn_had_ambiguous"], true, "{rec_amb}");
    assert_eq!(rec_amb["burn_ambiguous_rounds"], 1, "{rec_amb}");

    // The ambiguous burn (no burn_tx) landed in block 110 and reverted; committee gate passes block 110 without leaf.
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 111;
        n.blocks.insert(110, e1.to_vec());
    }
    w.eth.lock().unwrap().checkpoint_tip_id = Some(111);
    let st = ok(&w.b.send_back_status(id1.clone()));
    assert_eq!(st["stage"], "reverted", "{st}");
    assert_eq!(
        st["text"],
        "The burn was included but did not apply: nothing was burned, your tokens are still in your account. Start a new send-back."
    );
    assert!(st["wait"].is_null(), "{st}");
    assert!(st.get("note").is_none() || st["note"].is_null(), "{st}");

    // Every ambiguous-post field must be cleared when becoming reverted.
    let rec_rev = w.b.store().load().unwrap()["send_backs"][0].clone();
    for field in [
        "burn_may_have_posted",
        "burn_had_ambiguous",
        "burn_posted_at",
        "burn_post_block",
        "burn_ambiguous_at",
        "burn_ambiguous_block",
        "burn_ambiguous_from_restart",
        "burn_nonce_account",
        "burn_ambiguous_capped",
        "burn_watch_only",
        "burn_watch_note",
        "burn_ambiguous_rounds",
    ] {
        assert!(rec_rev[field].is_null(), "{field} must be cleared on reverted: {rec_rev}");
    }

    // Reverted is a final stage: polling again makes 0 chain reads and stays reverted.
    let st_again = ok(&w.b.send_back_status(id1.clone()));
    assert_eq!(st_again["stage"], "reverted", "{st_again}");
    assert_eq!((st_again["reads"]["lez"].as_u64(), st_again["reads"]["sepolia"].as_u64()), (Some(0), Some(0)), "{st_again}");

    // "Try again" on the reverted send-back answers that a new send-back is needed and never resets to planned or posts.
    let try_burn: Value = serde_json::from_str(&w.b.send_back_burn(id1.clone(), "{}".into())).unwrap();
    assert_eq!(try_burn["success"], false, "{try_burn}");
    assert!(try_burn["error"].as_str().unwrap_or("").contains("Start a new send-back"), "{try_burn}");
    let try_sub: Value = serde_json::from_str(&w.b.send_back_submit(id1.clone(), "0xbeef".into())).unwrap();
    assert_eq!(try_sub["success"], false, "{try_sub}");
    assert!(try_sub["error"].as_str().unwrap_or("").contains("Start a new send-back"), "{try_sub}");
    assert_eq!(w.net.0.lock().unwrap().relayed.len(), 0, "reverted send-back must never re-post to relay");
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["stage"], "reverted");

    // Planning again for the same token and amount works while the reverted one is still listed,
    // and produces a new exit at key_index 1.
    let plan2 = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id2 = plan2["id"].as_str().unwrap().to_owned();
    assert_eq!(plan2["stage"], "planned", "{plan2}");
    assert_ne!(id2, id1);
    assert_ne!(plan2["exit_commitment"], plan1["exit_commitment"]);
    let stored = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0]["key_index"], 0);
    assert_eq!(stored[0]["stage"], "reverted");
    assert_eq!(stored[1]["key_index"], 1);
    assert_eq!(stored[1]["stage"], "planned");
    let listed = ok(&w.b.send_backs());
    assert_eq!(listed["send_backs"].as_array().unwrap().len(), 2, "{listed}");
}

// ── Round 40: recover_exits (RFP-022 Reliability 5) ────────────────────

fn r40_exit_secret(written: &str, ctx_hex: &str, index: u64) -> [u8; 32] {
    sha256(&[b"r40-exit-k", written.as_bytes(), b"RFP022/exit", ctx_hex.as_bytes(), b"RFP022/ek", &index.to_be_bytes()])
}

struct RecoverWorld {
    b: Bridge,
    net: Arc<Net>,
    eth: Arc<Mutex<EthState>>,
    acct: String,
    pub_written: String,
    priv_written: String,
    cfg_id: [u8; 32],
    config_pda: [u8; 32],
    genesis: u64,
    exit_granted: Arc<Mutex<bool>>,
    dir: PathBuf,
}

impl Drop for RecoverWorld {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn recover_world(name: &str, exit_granted_init: bool) -> RecoverWorld {
    stand_in::reset();
    let dir = std::env::temp_dir().join(format!("lez-bridge-r40-{name}-{}-{}", std::process::id(), util::now_ms()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut d = config::builtin("bridge-test-network-v5").unwrap();
    // Keep FakeEth's BASE..=BASE+500 range within a single DEFAULT_LOG_SPAN chunk.
    d.vault_create_block = BASE;
    let acct = lez::b58(&sha256(&[b"r40-burner", name.as_bytes()]));
    let pub_written = format!("Public/{acct}");
    let priv_written = format!("Private/{acct}");
    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let config_pda = lez::pda(&bridge, &lez::CONFIG_SEED);
    let genesis = crate::lez_blocks::genesis_block(&d);
    let mut accounts = HashMap::new();
    accounts.insert(
        lez::b58(&config_pda),
        json!({ "nonce": 0, "data": { "actor_states": { d.bridge_program.clone(): bytes_json(&config_bytes(&d, 0)) } } }),
    );
    accounts.insert(
        acct.clone(),
        json!({ "nonce": 1, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM * 2)) } } }),
    );
    let net = Arc::new(Net(Mutex::new(NetState {
        url: Some(format!("https://stand-in-recover-{name}.test/")),
        accounts,
        tip: genesis + 20,
        ..Default::default()
    })));
    let eth = Arc::new(Mutex::new(EthState {
        logs: vec![relay_fee_menu_log(&[0u8; 20], &[&[50_000_000_000_000]], BASE + 1)],
        verify_ok: true,
        releasable_at: 1_800_000_000,
        ..Default::default()
    }));
    let mut cfg = Config::default();
    cfg.deployment = d.clone();
    let mut b = Bridge {
        data: dir.join("data"),
        cfg,
        fixtures: None,
        registry_cache: None,
        eth_override: Some(Box::new(FakeEth(eth.clone()))),
        relayed: Default::default(),
    };
    b.relayed.rpc_override = Some(net.clone());
    b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [{ "value": "50000000000000" }],
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    stand_in::answer(
        "granted_accounts",
        json!({
            "connected": true,
            "accounts": [
                { "account": pub_written, "account_kind": "public" },
                { "account": priv_written, "account_kind": "private" }
            ]
        }),
    );
    stand_in::answer("token_sources", json!([{ "token_program": d.token_program, "definitions": [], "app": "lez_bridge" }]));
    stand_in::answer("get_config", json!({ "names_network": "lez-0.4", "zone": { "channel": CHANNEL } }));
    let exit_granted = Arc::new(Mutex::new(exit_granted_init));
    let granted_ref = exit_granted.clone();
    stand_in::handle("app_secret", move |args| {
        let account = args[0].as_str().unwrap();
        let scope = args[1].as_str().unwrap();
        let ctx_hex = args[2].as_str().unwrap();
        let tag = args[3].as_str().unwrap();
        let first = args[4].as_u64().unwrap();
        let n = args[5].as_u64().unwrap();
        assert_eq!(scope, "RFP022/exit");
        assert_eq!(tag, "RFP022/ek");
        if !*granted_ref.lock().unwrap() {
            return json!({
                "success": true,
                "value": { "granted": false, "request": { "request": "sec-exit-1", "kind": "secret", "state": "pending", "scope": scope } },
                "error": null
            });
        }
        let values: Vec<String> = (first..first + n).map(|i| hex0x(&r40_exit_secret(account, ctx_hex, i))).collect();
        json!({ "success": true, "value": { "granted": true, "first": first, "values": values }, "error": null })
    });
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    RecoverWorld {
        b,
        net,
        eth,
        acct,
        pub_written,
        priv_written,
        cfg_id,
        config_pda,
        genesis,
        exit_granted,
        dir,
    }
}

fn r40_derive(w: &RecoverWorld, written: &str, recipient: &[u8; 20], fee: u128, index: u64) -> ([u8; 32], [u8; 32], [u8; 32], [u8; 32]) {
    let ctx = wallet::exit_context(&w.cfg_id, &[0u8; 20], DENOM, recipient, fee);
    let k = r40_exit_secret(written, &to_hex(&ctx), index);
    let e = wallet::exit_commitment(&k, recipient, &[0u8; 20], DENOM, fee, &w.cfg_id);
    let nf = wallet::release_nullifier(&k);
    let leaf = exit_leaf(&w.cfg_id, &[0u8; 20], DENOM, &e);
    (k, e, nf, leaf)
}

fn r40_lez_block(config_pda: &[u8; 32], e: &[u8; 32]) -> Vec<u8> {
    let mut b = vec![0xaa, 0xbb, 0xcc, 0xdd];
    b.extend_from_slice(config_pda);
    b.extend_from_slice(e);
    b.extend_from_slice(&[0x11, 0x22]);
    b
}

#[test]
fn r40_recover_exits_public_send_back_found_by_vault_leaf_and_advances() {
    let mut w = recover_world("vault-leaf", false);
    let recipient = [0x21u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let (k, e, nf, leaf) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.leaves.push(leaf);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf], BASE + 50));
    }
    let dests = json!([recipient_hex]).to_string();

    // First call asks for RFP022/exit approval once.
    let need = ok(&w.b.recover_exits(w.pub_written.clone(), dests.clone(), "20".into()));
    assert_eq!(need["needs"], "secret", "{need}");
    assert_eq!(need["request"]["scope"], "RFP022/exit");

    // Approve RFP022/exit and re-run: recovers the send-back by its vault leaf.
    *w.exit_granted.lock().unwrap() = true;
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), dests, "20".into()));
    assert!(res["reading"].is_null(), "{res}");
    assert_eq!(res["added"], 1, "{res}");
    assert_eq!(res["paid_dropped"], 0, "{res}");
    assert_eq!(res["scanned"]["eth_exit_leaves"], 1, "{res}");
    assert_eq!(res["limits"].as_array().unwrap().len(), 3, "{res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    let expected_id = format!("sb-{}", &to_hex(&e)[..16]);
    assert_eq!(found[0]["id"], expected_id);
    assert_eq!(found[0]["stage"], "burned");
    assert_eq!(found[0]["amount"], "0.01 ETH");
    assert_eq!(found[0]["recipient"], recipient_hex);
    assert_eq!(found[0]["source"], "vault");
    assert_eq!(found[0]["added"], true);

    // Stored record has all send_back_plan fields + burn_block/scanned_to, and never stores k'.
    let raw_pos = std::fs::read_to_string(w.b.data.join("positions.json")).unwrap();
    assert!(!raw_pos.contains(&to_hex(&k)), "exit secret must never be written to positions.json");
    assert!(!res.to_string().contains(&to_hex(&k)), "exit secret must never appear in reply");
    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    for field in [
        "id", "created", "deployment", "account", "symbol", "decimals", "eth_token", "definition",
        "denom_index", "denom", "recipient", "fee_choice", "max_relay_fee", "withdraw_fee",
        "key_index", "index_key", "exit_commitment", "release_nullifier", "exit_leaf", "burn_block", "scanned_to",
    ] {
        assert!(stored.get(field).is_some(), "missing field {field}: {stored}");
    }
    assert_eq!(stored["stage"], "burned");
    assert_eq!(stored["release_nullifier"], hex0x(&nf));
    assert_eq!(stored["exit_leaf"], hex0x(&leaf));
    assert!(stored.get("balance_at_plan").is_none());

    // send_back_status (sb_advance) moves the rebuilt `burned` record to `recorded` with root and releasable_at.
    let st = ok(&w.b.send_back_status(expected_id));
    assert_eq!(st["stage"], "recorded", "{st}");
    assert_eq!(st["leaf_index"], 0, "{st}");
    assert_eq!(st["root"], hex0x(&root_of(&[leaf])), "{st}");
    assert_eq!(st["releasable_at"], 1_800_000_000, "{st}");
}

#[test]
fn r40_recover_exits_public_send_back_found_only_in_lez_block_and_settles_by_vault_check() {
    let mut w = recover_world("lez-only", true);
    let recipient = [0x22u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let (_k, e, _nf, _leaf) = r40_derive(&w, &w.pub_written, &recipient, 0, 2);
    let burn_blk = w.genesis + 12;
    w.net.0.lock().unwrap().blocks.insert(burn_blk, r40_lez_block(&w.config_pda, &e));

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 1, "{res}");
    assert_eq!(res["scanned"]["eth_exit_leaves"], 0, "{res}");
    assert_eq!(res["scanned"]["lez_blocks"]["from"], w.genesis);
    assert_eq!(res["scanned"]["lez_blocks"]["to"], w.genesis + 20);
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    let id = found[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(found[0]["stage"], "checking");
    assert_eq!(found[0]["burn_block"], burn_blk);
    assert_eq!(found[0]["source"], "lez");

    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(stored["stage"], "checking");
    assert_eq!(stored["burn_check_vault"], true);
    assert_eq!(stored["burn_block"], burn_blk);
    assert_eq!(stored["scanned_to"], burn_blk);
    assert!(stored.get("balance_at_plan").is_none());

    // While no vault update contains it (and no committee gate past burn_block), status stays `checking`.
    let st_wait = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(st_wait["stage"], "checking", "{st_wait}");

    // When a finalized bridge update passes burn_block without the leaf (reverted burn), vault check settles it to `reverted`.
    w.eth.lock().unwrap().checkpoint_tip_id = Some(burn_blk + 5);
    w.b.clear_gate_caches_for_chain(w.b.cfg.deployment.chain_id);
    let st_rev = ok(&w.b.send_back_status(id));
    assert_eq!(st_rev["stage"], "reverted", "{st_rev}");
}

#[test]
fn r40_recover_exits_drops_paid_and_scans_gap_rounds_past_64() {
    let mut w = recover_world("paid-gap", true);
    let recipient = [0x23u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let (_, _, nf0, leaf0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    let (_, _, nf60, leaf60) = r40_derive(&w, &w.pub_written, &recipient, 0, 60);
    let (_, e65, _, leaf65) = r40_derive(&w, &w.pub_written, &recipient, 0, 65);
    {
        let mut x = w.eth.lock().unwrap();
        x.leaves.extend([leaf0, leaf60, leaf65]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf0, leaf60, leaf65], BASE + 50));
        x.spent_nullifiers.insert(nf0);
        x.spent_nullifiers.insert(nf60);
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["paid_dropped"], 2, "{res}");
    assert_eq!(res["added"], 1, "{res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    assert_eq!(found[0]["key_index"], 65, "{res}");
    assert_eq!(found[0]["exit_commitment"], hex0x(&e65));
    assert_eq!(w.b.store().load().unwrap()["send_backs"].as_array().unwrap().len(), 1);

    // exit_next raised past 65 (= 66) under BOTH key formats (`sendback/...` and `exit/...`).
    let wstate = w.b.wstate().unwrap();
    let eth_zero = eth::addr_hex(&[0u8; 20]);
    let rec_low = eth::addr_hex(&recipient);
    let sb_key = format!("sendback/{}/{eth_zero}/{DENOM}/{rec_low}/0", w.pub_written);
    let rdm_key = format!("exit/{}/{eth_zero}/{DENOM}/{rec_low}/0", w.acct);
    assert_eq!(wstate["exit_next"][&sb_key], 66, "{wstate}");
    assert_eq!(wstate["exit_next"][&rdm_key], 66, "{wstate}");

    // Also verify send_back_plan on a fresh install generalizes past index 64 (finds 65, picks 66).
    let _ = std::fs::remove_file(w.b.data.join("wallet.json"));
    let code = WithdrawTo { chain_id: w.b.cfg.deployment.chain_id, vault: w.b.cfg.deployment.vault, recipient, fee_choice: 0 }.encode();
    let planned = ok(&w.b.send_back_plan("ETH".into(), "0".into(), w.pub_written.clone(), code));
    let (_, e66, _, _) = r40_derive(&w, &w.pub_written, &recipient, 0, 66);
    assert_eq!(planned["exit_commitment"], hex0x(&e66), "fresh send_back_plan must scan past 64 and pick 66");
}

#[test]
fn r40_recover_exits_rebuilds_private_redeem_piece_display_only() {
    let mut w = recover_world("private-redeem", true);
    let recipient = [0x24u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let menu_fee = 50_000_000_000_000u128; // fee_choice 1 from current relay_fee_menu
    let (_k, e, nf, _leaf) = r40_derive(&w, &w.priv_written, &recipient, menu_fee, 3);
    let burn_blk = w.genesis + 7;
    w.net.0.lock().unwrap().blocks.insert(burn_blk, r40_lez_block(&w.config_pda, &e));

    let res = ok(&w.b.recover_exits(w.priv_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["account_kind"], "private", "{res}");
    assert_eq!(res["added"], 1, "{res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    assert_eq!(found[0]["kind"], "redeem");
    assert_eq!(found[0]["stage"], "burned");
    assert_eq!(found[0]["fee_choice"], 1);
    assert_eq!(found[0]["burn_block"], burn_blk);

    let redeems = w.b.store().load().unwrap()["redeems"].as_array().cloned().unwrap();
    assert_eq!(redeems.len(), 1, "{redeems:?}");
    let plan = &redeems[0];
    assert_eq!(plan["symbol"], "ETH");
    assert_eq!(plan["eth_token"], eth::addr_hex(&[0u8; 20]));
    assert_eq!(plan["eth_to"], recipient_hex);
    assert_eq!(plan["exits_possible"], true);
    assert_eq!(plan["wallet"], "names");
    let piece = &plan["pieces"][0];
    assert_eq!(piece["exit_commitment"], hex0x(&e));
    assert_eq!(piece["release_nullifier"], hex0x(&nf));
    assert_eq!(piece["key_index"], 3);
    assert_eq!(piece["burned"], true);
    assert_eq!(piece["burn_block"], burn_blk);
    assert!(!piece["request"].is_null(), "rebuilt redeem piece must have non-null request: {piece}");

    // Display-only in exits(), and redeem() refuses to propose it again.
    let exits_view = ok(&w.b.exits());
    assert_eq!(exits_view["exits"].as_array().unwrap().len(), 1, "{exits_view}");
    assert_eq!(exits_view["exits"][0]["stage"], "burned", "{exits_view}");
    let plan_id = plan["id"].as_str().unwrap().to_owned();
    let again: Value = serde_json::from_str(&w.b.redeem(plan_id, "{}".into())).unwrap();
    assert_eq!(again["success"], false, "{again}");
    assert!(again["error"].as_str().unwrap().contains("proposed already"), "{again}");
    assert!(stand_in::asked().iter().all(|(m, _)| m != "propose_private_call"));
}

#[test]
fn r40_recover_exits_running_twice_adds_nothing_and_never_overwrites() {
    let mut w = recover_world("twice", true);
    let recipient = [0x25u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let (_, e_pub, _, leaf_pub) = r40_derive(&w, &w.pub_written, &recipient, 0, 1);
    let (_, e_priv, _, leaf_priv) = r40_derive(&w, &w.priv_written, &recipient, 0, 2);
    {
        let mut x = w.eth.lock().unwrap();
        x.leaves.extend([leaf_pub, leaf_priv]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_pub, leaf_priv], BASE + 50));
    }

    // 1. Public send-back: first run adds 1; mutate stored record; second run adds 0 and does not overwrite.
    let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r1["added"], 1, "{r1}");
    let mut all_pos = w.b.store().load().unwrap();
    all_pos["send_backs"][0]["stage"] = json!("recorded");
    all_pos["send_backs"][0]["custom_marker"] = json!("keep-me");
    w.b.store().save(&all_pos).unwrap();

    let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r2["added"], 0, "{r2}");
    assert_eq!(r2["found"][0]["added"], false, "{r2}");
    assert_eq!(r2["found"][0]["stage"], "recorded", "{r2}");
    let sbs = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    assert_eq!(sbs.len(), 1);
    assert_eq!(sbs[0]["custom_marker"], "keep-me", "stored send-back must never be overwritten");
    assert_eq!(sbs[0]["exit_commitment"], hex0x(&e_pub));

    // 2. Private redeem with clock-based plan id already in positions.json: dedup by exit_commitment!
    let mut all_pos = w.b.store().load().unwrap();
    all_pos["redeems"] = json!([{
        "id": "rdm-1700000000000",
        "symbol": "ETH",
        "eth_token": eth::addr_hex(&[0u8; 20]),
        "eth_to": recipient_hex,
        "exits_possible": true,
        "wallet": "names",
        "custom_marker": "keep-redeem",
        "pieces": [{
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "denom_text": "0.01",
            "exit_commitment": hex0x(&e_priv),
            "burned": true,
            "request": "pc-existing"
        }]
    }]);
    w.b.store().save(&all_pos).unwrap();

    let p1 = ok(&w.b.recover_exits(w.priv_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(p1["added"], 0, "{p1}");
    assert_eq!(p1["found"][0]["id"], "rdm-1700000000000-0", "{p1}");
    assert_eq!(p1["found"][0]["added"], false, "{p1}");
    let rdms = w.b.store().load().unwrap()["redeems"].as_array().cloned().unwrap();
    assert_eq!(rdms.len(), 1);
    assert_eq!(rdms[0]["custom_marker"], "keep-redeem", "stored redeem must never be overwritten");
}

#[test]
fn r40_recover_exits_address_not_given_finds_nothing_and_validates_inputs() {
    let mut w = recover_world("wrong-addr", true);
    let real_recipient = [0x26u8; 20];
    let other_recipient = [0x27u8; 20];
    let (_, e, _, leaf) = r40_derive(&w, &w.pub_written, &real_recipient, 0, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.leaves.push(leaf);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf], BASE + 50));
    }
    w.net.0.lock().unwrap().blocks.insert(w.genesis + 5, r40_lez_block(&w.config_pda, &e));

    // Searching with a different Ethereum address finds nothing.
    let res = ok(&w.b.recover_exits(
        w.pub_written.clone(),
        json!([util::checksum_address(&other_recipient)]).to_string(),
        "20".into(),
    ));
    assert_eq!(res["found"].as_array().unwrap().len(), 0, "{res}");
    assert_eq!(res["added"], 0, "{res}");
    assert!(w.b.store().load().unwrap()["send_backs"].is_null());

    // Input validation: empty array, >8 addresses, zero address, and CLI mode are refused.
    let err_empty: Value = serde_json::from_str(&w.b.recover_exits(w.pub_written.clone(), "[]".into(), "20".into())).unwrap();
    assert_eq!(err_empty["success"], false);
    let nine: Vec<String> = (1u8..=9).map(|b| util::checksum_address(&[b; 20])).collect();
    let err_nine: Value = serde_json::from_str(&w.b.recover_exits(w.pub_written.clone(), json!(nine).to_string(), "20".into())).unwrap();
    assert_eq!(err_nine["success"], false);
    let err_zero: Value = serde_json::from_str(&w.b.recover_exits(w.pub_written.clone(), json!(["0x0000000000000000000000000000000000000000"]).to_string(), "20".into())).unwrap();
    assert_eq!(err_zero["success"], false);
    w.b.cfg.wallet = "cli".into();
    let err_cli: Value = serde_json::from_str(&w.b.recover_exits(w.pub_written.clone(), json!([util::checksum_address(&real_recipient)]).to_string(), "20".into())).unwrap();
    assert_eq!(err_cli["success"], false);
}

#[test]
fn r40_recover_exits_answers_reading_while_lez_cache_catches_up() {
    let mut w = recover_world("reading", true);
    let recipient = [0x28u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    // Tip more than BACKGROUND_THRESHOLD (500) blocks ahead of genesis triggers Reading state.
    w.net.0.lock().unwrap().tip = w.genesis + 1_000;

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res["reading"].is_object(), "expected reading state while Logos cache catches up: {res}");
    assert_eq!(res["reading"]["target_block"], w.genesis + 1_000, "{res}");
    assert!(res["reading"]["message"].as_str().unwrap_or("").contains("Logos blocks"), "{res}");
    assert_eq!(res["found"].as_array().unwrap().len(), 0, "{res}");
    assert_eq!(res["wallet_calls"], 0, "must not spam app_secret while Logos blocks are still catching up");
    assert_eq!(res["limits"].as_array().unwrap().len(), 3, "{res}");
}

// ── Round 41: receipt-based burn result (RFP-022 Reliability 5, 6) ─────

#[test]
fn r41_applied_burn_followed_by_equal_inflow_decides_burned_from_receipt() {
    // Review's exact case: account starts with 20 (DENOM * 2), burns 10 (DENOM), then receives an
    // inflow of 10 (e.g. a relayed claim into the same public account) so balance is STILL 20.
    // Receipt says success: true -> "burned", never "reverted", and getAccount is never read to decide.
    let mut w = world("r41-equal-inflow", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    let s0 = ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    assert_eq!(s0["stage"], "burning", "{s0}");

    // Balance in mock stays DENOM * 2 (as if -DENOM burn + DENOM inflow); receipt says success: true.
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 130;
        n.tx_blocks.insert(tx_hash.clone(), 130);
        n.tx_receipts.insert(
            tx_hash,
            json!({
                "success": true,
                "fee": { "gas_exec": 500, "gas_stor": 10, "fee_base": 8, "tip": 0, "refund": 5 }
            }),
        );
    }
    let s1 = ok(&w.b.send_back_status(id));
    assert_eq!((s1["stage"].as_str(), s1["burn_block"].as_u64()), (Some("burned"), Some(130)), "{s1}");
    let asked = w.net.0.lock().unwrap().asked.clone();
    assert!(asked.iter().any(|m| m == "getTransactionReceipt"), "must read receipt: {asked:?}");
    assert!(!asked.iter().any(|m| m == "getAccount"), "must NOT read balance to decide burn result: {asked:?}");
}

#[test]
fn r41_receipt_false_marks_reverted_and_later_poll_makes_zero_reads() {
    let mut w = world("r41-receipt-false", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);
    w.eth.lock().unwrap().checkpoint_tip_id = Some(100);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 140;
        n.tx_blocks.insert(tx_hash.clone(), 140);
        n.tx_receipts.insert(tx_hash, json!({ "success": false, "fee": { "gas_exec": 200 } }));
    }
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "reverted", "{s1}");
    assert_eq!(
        s1["text"],
        "The burn was included but did not apply: nothing was burned, your tokens are still in your account. Start a new send-back."
    );

    // Later poll makes 0 chain reads (neither LEZ nor Sepolia).
    w.net.0.lock().unwrap().asked.clear();
    w.eth.lock().unwrap().seen.clear();
    let s2 = ok(&w.b.send_back_status(id));
    assert_eq!(s2["stage"], "reverted", "{s2}");
    assert_eq!((s2["reads"]["lez"].as_u64(), s2["reads"]["sepolia"].as_u64()), (Some(0), Some(0)), "{s2}");
    assert!(w.net.0.lock().unwrap().asked.is_empty(), "reverted poll must make 0 LEZ calls");
    assert!(w.eth.lock().unwrap().seen.is_empty(), "reverted poll must make 0 Ethereum calls");
}

#[test]
fn r41_receipt_null_stays_checking_repolls_receipt_and_settles_by_vault_or_gate() {
    let mut w = world("r41-receipt-null", "bridge-test-network-v4");
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let acct = format!("Public/{}", w.acct);
    let tx_hash = "cd".repeat(32);
    w.eth.lock().unwrap().checkpoint_tip_id = Some(150);

    // Case 1: receipt is null -> stays checking with burn_check_vault=true, next poll reads receipt
    // again, and when leaf appears in vault it transitions to "recorded".
    let plan1 = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), w.code.clone()));
    let id1 = plan1["id"].as_str().unwrap().to_owned();
    let e1 = util::hex32(plan1["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf1 = exit_leaf(&cfg, &[0; 20], DENOM, &e1);
    ok(&w.b.send_back_submit(id1.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 160;
        n.tx_blocks.insert(tx_hash.clone(), 160);
        n.tx_receipts.insert(tx_hash.clone(), Value::Null);
    }
    let st1 = ok(&w.b.send_back_status(id1.clone()));
    assert_eq!(st1["stage"], "checking", "{st1}");
    let txt1 = st1["text"].as_str().unwrap_or("");
    assert!(txt1.contains("block 160") && txt1.to_ascii_lowercase().contains("checking its result"), "{st1}");
    assert!(!txt1.to_ascii_lowercase().contains("balance"), "checking text must not mention balances: {st1}");
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["burn_check_vault"], true);

    // Second poll while receipt is still null MUST read getTransactionReceipt again AND check vault.
    w.net.0.lock().unwrap().asked.clear();
    let st1b = ok(&w.b.send_back_status(id1.clone()));
    assert_eq!(st1b["stage"], "checking", "{st1b}");
    assert!(
        w.net.0.lock().unwrap().asked.iter().any(|m| m == "getTransactionReceipt"),
        "must re-poll receipt while checking even with burn_check_vault=true"
    );

    // Vault update includes leaf1 -> transitions to "recorded".
    {
        let mut x = w.eth.lock().unwrap();
        x.checkpoint_tip_id = Some(165);
        x.logs.push(update_log(0, &[leaf1], &[leaf1], BASE + 10));
        x.leaves = vec![leaf1];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    let st1c = ok(&w.b.send_back_status(id1));
    assert_eq!((st1c["stage"].as_str(), st1c["leaf_index"].as_u64()), (Some("recorded"), Some(0)), "{st1c}");

    // Case 2: receipt is null (also simulated on an old stored "checking" record without burn_check_vault)
    // and gate passes burn_block without its leaf -> transitions to "reverted".
    let plan2 = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id2 = plan2["id"].as_str().unwrap().to_owned();
    ok(&w.b.send_back_submit(id2.clone(), "0xabcd".into()));
    {
        let mut all = w.b.store().load().unwrap();
        let rec = all["send_backs"].as_array_mut().unwrap().iter_mut().find(|x| x["id"] == id2).unwrap();
        rec["stage"] = json!("checking");
        rec["burn_block"] = json!(170);
        // Simulate an old record with no burn_check_vault field at all.
        rec.as_object_mut().unwrap().remove("burn_check_vault");
        w.b.store().save(&all).unwrap();
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.tx_receipts.insert(tx_hash, Value::Null);
    }
    w.eth.lock().unwrap().checkpoint_tip_id = Some(175);
    let st2 = ok(&w.b.send_back_status(id2));
    assert_eq!(st2["stage"], "reverted", "old checking record with null receipt and gate past burn_block must revert: {st2}");
}

#[test]
fn r41_no_burn_tx_never_reads_balance_and_outflow_does_not_mark_burned() {
    // Reverse bug from the review: a reverted burn with NO burn_tx (found by block scan) followed by
    // an unrelated outflow of DENOM must NOT be marked "burned"; getAccount is never called to decide;
    // it stays "checking" with burn_check_vault=true and settles "reverted" once the gate passes it.
    let mut w = world("r41-no-tx-outflow", "bridge-test-network-v4");
    let d = w.b.cfg.deployment.clone();
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    w.eth.lock().unwrap().checkpoint_tip_id = Some(100);

    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 120;
        n.blocks.insert(115, e.to_vec());
        // Unrelated outflow of DENOM: balance dropped from DENOM * 2 to DENOM!
        let after = json!({ "nonce": 2, "data": { "actor_states": { d.token_program.clone(): bytes_json(&holding(&d.tokens[0].definition, DENOM)) } } });
        n.accounts.insert(w.acct.clone(), after);
    }
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!((s1["stage"].as_str(), s1["burn_block"].as_u64()), (Some("checking"), Some(115)), "must NOT mark burned from outflow: {s1}");
    assert_eq!(w.b.store().load().unwrap()["send_backs"][0]["burn_check_vault"], true);
    let asked = w.net.0.lock().unwrap().asked.clone();
    assert!(!asked.iter().any(|m| m == "getAccount"), "must NOT read balance for burn decision: {asked:?}");
    assert!(!asked.iter().any(|m| m == "getTransactionReceipt"), "no burn_tx -> no receipt call: {asked:?}");

    // Gate passes block 115 without the exit leaf -> settles to "reverted".
    w.eth.lock().unwrap().checkpoint_tip_id = Some(116);
    let s2 = ok(&w.b.send_back_status(id));
    assert_eq!(s2["stage"], "reverted", "{s2}");
}

#[test]
fn r41_recover_exits_repairs_wrong_reverted_by_vault_and_receipt_and_leaves_correct_reverted() {
    let mut w = recover_world("r41-repair-sb", true);
    let d = w.b.cfg.deployment.clone();
    let recipient = [0x31u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    let (_, e_vault, nf_vault, leaf_vault) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    let (_, e_rcpt, nf_rcpt, leaf_rcpt) = r40_derive(&w, &w.pub_written, &recipient, 0, 1);
    let (_, e_real_rev, nf_real_rev, leaf_real_rev) = r40_derive(&w, &w.pub_written, &recipient, 0, 2);
    let (_, e_other, nf_other, leaf_other) = r40_derive(&w, &w.pub_written, &recipient, 0, 3);

    let blk_vault = w.genesis + 4;
    let blk_rcpt = w.genesis + 7;
    let blk_real_rev = w.genesis + 9;
    let tx_rcpt = "aa".repeat(32);
    let tx_real_rev = "bb".repeat(32);

    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf_vault], &[leaf_vault], BASE + 10));
        x.leaves = vec![leaf_vault];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.blocks.insert(blk_vault, r40_lez_block(&w.config_pda, &e_vault));
        n.blocks.insert(blk_rcpt, r40_lez_block(&w.config_pda, &e_rcpt));
        n.blocks.insert(blk_real_rev, r40_lez_block(&w.config_pda, &e_real_rev));
        n.tx_receipts.insert(tx_rcpt.clone(), json!({ "success": true, "fee": { "gas_exec": 90 } }));
        n.tx_receipts.insert(tx_real_rev.clone(), json!({ "success": false, "fee": { "gas_exec": 90 } }));
    }

    let make_sb = |id: &str, e: [u8; 32], nf: [u8; 32], leaf: [u8; 32], ki: u64, stage: &str, burn_tx: Value, burn_block: Value| {
        json!({
            "id": id,
            "created": util::now_ms(),
            "deployment": d.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": d.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 0,
            "max_relay_fee": "0",
            "withdraw_fee": "0",
            "key_index": ki,
            "index_key": format!("sendback/{}/{}/{}/{}/0", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient)),
            "exit_commitment": hex0x(&e),
            "release_nullifier": hex0x(&nf),
            "exit_leaf": hex0x(&leaf),
            "words_text": "test",
            "burn_tx": burn_tx,
            "burn_block": burn_block,
            "scanned_to": 0,
            "stage": stage,
        })
    };

    let sb_vault = make_sb("sb-wrong-vault", e_vault, nf_vault, leaf_vault, 0, "reverted", Value::Null, json!(blk_vault));
    let sb_rcpt = make_sb("sb-wrong-rcpt", e_rcpt, nf_rcpt, leaf_rcpt, 1, "reverted", json!(tx_rcpt), json!(blk_rcpt));
    let sb_real_rev = make_sb("sb-real-rev", e_real_rev, nf_real_rev, leaf_real_rev, 2, "reverted", json!(tx_real_rev), json!(blk_real_rev));
    let sb_other = make_sb("sb-keep-planned", e_other, nf_other, leaf_other, 3, "planned", Value::Null, Value::Null);
    {
        let mut all = w.b.store().load().unwrap();
        all["send_backs"] = json!([sb_vault, sb_rcpt, sb_real_rev.clone(), sb_other.clone()]);
        w.b.store().save(&all).unwrap();
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 0, "{res}");
    let repaired = res["repaired"].as_array().unwrap();
    assert_eq!(repaired.len(), 2, "must repair exactly the 2 wrong reverted send-backs: {res}");
    for r in repaired {
        assert_eq!(r["from_stage"], "reverted");
        assert_eq!(r["stage"], "burned");
        assert_eq!(r["note"], "this send-back was shown as reverted; its burn did apply");
    }
    let repaired_ids: Vec<&str> = repaired.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert!(repaired_ids.contains(&"sb-wrong-vault"), "{repaired:?}");
    assert!(repaired_ids.contains(&"sb-wrong-rcpt"), "{repaired:?}");

    let stored = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    assert_eq!(stored[0]["stage"], "burned");
    assert_eq!(stored[0]["burn_block"], blk_vault);
    assert_eq!(stored[1]["stage"], "burned");
    assert_eq!(stored[1]["burn_block"], blk_rcpt);
    // Correct reverted and unrelated planned send-backs are completely untouched!
    assert_eq!(stored[2], sb_real_rev, "correct reverted must be untouched");
    assert_eq!(stored[3], sb_other, "other stored send-back must be untouched");

    // sb_advance takes the repaired vault send-back on to "recorded".
    let st = ok(&w.b.send_back_status("sb-wrong-vault".into()));
    assert_eq!((st["stage"].as_str(), st["leaf_index"].as_u64()), (Some("recorded"), Some(0)), "{st}");
}

#[test]
fn r41_recover_exits_repairs_unanswered_redeem_piece_and_leaves_other_pieces_alone() {
    let mut w = recover_world("r41-repair-rdm", true);
    let recipient = [0x32u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    let (_, e_unans, nf_unans, _) = r40_derive(&w, &w.priv_written, &recipient, 0, 0);
    let (_, e_planned, nf_planned, _) = r40_derive(&w, &w.priv_written, &recipient, 0, 1);
    let blk_unans = w.genesis + 6;
    let blk_planned = w.genesis + 8;
    {
        let mut n = w.net.0.lock().unwrap();
        n.blocks.insert(blk_unans, r40_lez_block(&w.config_pda, &e_unans));
        n.blocks.insert(blk_planned, r40_lez_block(&w.config_pda, &e_planned));
    }

    let piece_planned = json!({
        "denom_index": 0,
        "denom": DENOM.to_string(),
        "denom_text": "0.01",
        "from": w.acct,
        "from_kind": "private",
        "relay_fee": "0",
        "relay_fee_text": "0",
        "withdraw_fee": "0",
        "receive": DENOM.to_string(),
        "receive_text": "0.01",
        "exit_commitment": hex0x(&e_planned),
        "release_nullifier": hex0x(&nf_planned),
        "key_index": 1,
        "burned": false,
        "request": null,
    });
    let plan = json!({
        "id": "rdm-r41-unans",
        "symbol": "ETH",
        "eth_token": eth::addr_hex(&[0u8; 20]),
        "eth_to": recipient_hex,
        "amount_text": "0.02",
        "receive_text": "0.02",
        "relay_fee_index": 0,
        "exits_possible": true,
        "wallet": "names",
        "deployment": w.b.cfg.deployment.name,
        "pieces": [
            {
                "denom_index": 0,
                "denom": DENOM.to_string(),
                "denom_text": "0.01",
                "from": w.acct,
                "from_kind": "private",
                "relay_fee": "0",
                "relay_fee_text": "0",
                "withdraw_fee": "0",
                "receive": DENOM.to_string(),
                "receive_text": "0.01",
                "exit_commitment": hex0x(&e_unans),
                "release_nullifier": hex0x(&nf_unans),
                "key_index": 0,
                "burned": false,
                "request": "unanswered",
            },
            piece_planned.clone(),
        ],
    });
    {
        let mut all = w.b.store().load().unwrap();
        all["redeems"] = json!([plan]);
        w.b.store().save(&all).unwrap();
    }

    let res = ok(&w.b.recover_exits(w.priv_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 0, "{res}");
    let repaired = res["repaired"].as_array().unwrap();
    assert_eq!(repaired.len(), 1, "{res}");
    assert_eq!(repaired[0]["id"], "rdm-r41-unans-0");
    assert_eq!(repaired[0]["from_stage"], "unanswered");
    assert_eq!(repaired[0]["stage"], "burned");
    assert_eq!(repaired[0]["burn_block"], blk_unans);

    let pieces = w.b.store().load().unwrap()["redeems"][0]["pieces"].as_array().cloned().unwrap();
    assert_eq!(pieces[0]["burned"], true);
    assert_eq!(pieces[0]["burn_block"], blk_unans);
    assert_eq!(pieces[0]["request"], "unanswered");
    assert_eq!(pieces[1], piece_planned, "non-unanswered redeem piece must never be touched");
}

#[test]
fn r41_recover_exits_lez_unreadable_still_returns_ethereum_findings_with_note() {
    let mut w = recover_world("r41-lez-unreadable", true);
    let recipient = [0x33u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    let (_, e_vault, _, leaf_vault) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf_vault], &[leaf_vault], BASE + 10));
        x.leaves = vec![leaf_vault];
    }
    // Fail getLastBlockId with a permanent refusal so sync_lez_blocks fails immediately.
    w.net
        .0
        .lock()
        .unwrap()
        .fail_next
        .entry("getLastBlockId".into())
        .or_default()
        .push_back(Some(Problem::new("refused", "Logos endpoint down for test".into())));

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 1, "must still recover Ethereum vault findings when Logos is unreadable: {res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    assert_eq!(found[0]["exit_commitment"], hex0x(&e_vault));
    assert_eq!(found[0]["source"], "vault");
    assert_eq!(found[0]["stage"], "burned");
    assert!(res["scanned"]["lez_blocks"].is_null(), "{res}");
    let note = res["note"].as_str().unwrap_or("");
    assert!(
        note.contains("burns not yet recorded on Ethereum may be missing"),
        "expected plain Logos-unreadable note, got: {res}"
    );
    assert_eq!(res["notes"].as_array().unwrap().len(), 1);
}

#[test]
fn r41_recover_exits_partial_registry_notes_only_fee_zero_tried_and_why() {
    let mut w = recover_world("r41-partial-reg", true);
    let recipient = [0x34u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    // Simulate a partial registry where the Ethereum vault read failed (so vault is null and no
    // relay_fee_menu is available; denoms came from LEZ).
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "partial": true,
            "vault": null,
            "problems": ["Ethereum vault: timed out reading relay_fee_menu"],
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [],
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    let (_, e0, _, leaf0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(update_log(0, &[leaf0], &[leaf0], BASE + 10));
        x.leaves = vec![leaf0];
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 1, "{res}");
    assert_eq!(res["found"][0]["exit_commitment"], hex0x(&e0));
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    assert_eq!(combos.len(), 1, "only fee 0 should be in scanned combinations: {combos:?}");
    assert_eq!(combos[0]["fee_choice"], 0);
    let note = res["note"].as_str().unwrap_or("");
    assert!(
        note.contains("Only fee 0") && note.contains("timed out reading relay_fee_menu"),
        "expected partial-registry fee-0 note with reason, got: {res}"
    );
}

#[test]
fn r41_malformed_receipt_stays_checking_without_backoff_never_reverts_or_burns() {
    let mut w = world("r41-malformed-rcpt", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 150;
        n.tx_blocks.insert(tx_hash.clone(), 150);
        // Malformed receipt (missing "success" bool): never reverts or marks burned on its own;
        // R43 delegates to the vault/gate check in the same poll instead of backing off forever.
        n.tx_receipts.insert(tx_hash, json!({ "fee": { "gas_exec": 1 } }));
    }
    let st = ok(&w.b.send_back_status(id));
    assert_eq!(st["stage"], "checking", "malformed receipt must stay checking when vault has no leaf: {st}");
    assert_ne!(st["busy"], true, "malformed receipt must not get stuck in outage backoff: {st}");
    assert_eq!(
        w.b.store().load().unwrap()["send_backs"][0]["burn_check_vault"],
        true,
        "malformed receipt must enable vault/gate check in the same poll"
    );
}

// ── Round 42: recover_exits tries every historical relay-fee menu ───────

fn encode_relay_fee_menus(menus: &[&[u128]]) -> Vec<u8> {
    let n = menus.len();
    let mut out = Vec::new();
    out.extend_from_slice(&eth::word_u64(0x20));
    out.extend_from_slice(&eth::word_u64(n as u64));
    let mut rel_off = (n * 32) as u64;
    for inner in menus {
        out.extend_from_slice(&eth::word_u64(rel_off));
        rel_off += ((1 + inner.len()) * 32) as u64;
    }
    for inner in menus {
        out.extend_from_slice(&eth::word_u64(inner.len() as u64));
        for &v in *inner {
            let mut w = [0u8; 32];
            w[16..].copy_from_slice(&v.to_be_bytes());
            out.extend_from_slice(&w);
        }
    }
    out
}

fn relay_fee_menu_log_at(token: &[u8; 20], menus: &[&[u128]], block: u64, log_index: u64) -> Value {
    json!({
        "topics": [
            hex0x(&crate::vault::relay_fee_menu_set_topic()),
            hex0x(&eth::word_address(token)),
        ],
        "data": hex0x(&encode_relay_fee_menus(menus)),
        "blockNumber": format!("0x{block:x}"),
        "logIndex": format!("0x{log_index:x}"),
        "transactionHash": format!("0x{}", "cc".repeat(32)),
    })
}

fn relay_fee_menu_log(token: &[u8; 20], menus: &[&[u128]], block: u64) -> Value {
    relay_fee_menu_log_at(token, menus, block, 0)
}

#[test]
fn r42_recover_exits_finds_earlier_menu_exit_and_marks_record_and_answer() {
    let mut w = recover_world("r42-earlier-menu", true);
    let recipient = [0x41u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    // Current menu in recover_world is [50_000_000_000_000]; earlier menu listed 25_000_000_000_000
    // at position 1 (choice 2).
    let earlier_fee = 25_000_000_000_000u128;
    let other_earlier = 10_000_000_000_000u128;
    let (_k_pub, e_pub, nf_pub, leaf_pub) = r40_derive(&w, &w.pub_written, &recipient, earlier_fee, 1);
    let (_k_priv, e_priv, _nf_priv, _leaf_priv) = r40_derive(&w, &w.priv_written, &recipient, earlier_fee, 2);
    let priv_blk = w.genesis + 8;
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[other_earlier, earlier_fee]], BASE + 5));
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[50_000_000_000_000]], BASE + 10));
        x.leaves.push(leaf_pub);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_pub], BASE + 50));
    }
    w.net.0.lock().unwrap().blocks.insert(priv_blk, r40_lez_block(&w.config_pda, &e_priv));

    // Public send-back made with the earlier-menu fee is found, rebuilt, marked, and advances.
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res["note"].is_null(), "expected no fallback note: {res}");
    assert_eq!(res["added"], 1, "{res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    assert_eq!(found[0]["exit_commitment"], hex0x(&e_pub));
    assert!(found[0]["fee_choice"].is_null(), "earlier-menu exit should have fee_choice: null: {res}");
    assert_eq!(found[0]["fee_from"], "earlier menu", "{res}");
    assert_eq!(found[0]["max_relay_fee"], earlier_fee.to_string(), "{res}");
    // Limit text 2 describes history scan + cost.
    let limit1 = res["limits"][1].as_str().unwrap_or("");
    assert!(
        limit1.contains("every relay-fee menu") && limit1.contains("log read") && limit1.contains("wallet calls"),
        "expected updated limit text, got: {limit1}"
    );

    let expected_words = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 2,
        }
        .digest(),
    );
    let choice0_words = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 0,
        }
        .digest(),
    );
    assert_ne!(expected_words, choice0_words);

    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert!(stored["fee_choice"].is_null(), "{stored}");
    assert_eq!(stored["fee_from"], "earlier menu", "{stored}");
    assert_eq!(stored["max_relay_fee"], earlier_fee.to_string(), "{stored}");
    assert_eq!(stored["release_nullifier"], hex0x(&nf_pub));
    assert_eq!(stored["words_text"], expected_words, "earlier-menu words_text must match choice 2, not choice 0: {stored}");
    assert!(stored["words_note"].is_null(), "{stored}");

    let id = found[0]["id"].as_str().unwrap().to_owned();
    let st = ok(&w.b.send_back_status(id));
    assert_eq!(st["stage"], "recorded", "{st}");
    assert_eq!(st["relay_fee_text"], "0.000025 ETH", "{st}");
    assert_eq!(st["fee_from"], "earlier menu", "{st}");
    assert_eq!(st["words_text"], expected_words, "{st}");
    assert!(st["words_note"].is_null(), "{st}");

    // Running twice still adds nothing.
    let res2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res2["added"], 0, "{res2}");
    assert_eq!(w.b.store().load().unwrap()["send_backs"].as_array().unwrap().len(), 1);

    // Private redeem piece made with the earlier-menu fee is also found and marked.
    let pres = ok(&w.b.recover_exits(w.priv_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(pres["added"], 1, "{pres}");
    assert_eq!(pres["found"][0]["kind"], "redeem");
    assert!(pres["found"][0]["fee_choice"].is_null(), "{pres}");
    assert_eq!(pres["found"][0]["fee_from"], "earlier menu", "{pres}");
    assert_eq!(pres["found"][0]["max_relay_fee"], earlier_fee.to_string(), "{pres}");
    let plan = w.b.store().load().unwrap()["redeems"][0].clone();
    assert!(plan["relay_fee_index"].is_null(), "{plan}");
    assert_eq!(plan["fee_from"], "earlier menu", "{plan}");
    assert_eq!(plan["pieces"][0]["relay_fee"], earlier_fee.to_string(), "{plan}");
    assert_eq!(plan["pieces"][0]["fee_from"], "earlier menu", "{plan}");
    let exits_view = ok(&w.b.exits());
    assert_eq!(exits_view["exits"][0]["relay_fee_text"], "0.000025", "{exits_view}");
    assert_eq!(exits_view["exits"][0]["fee_from"], "earlier menu", "{exits_view}");
}

#[test]
fn r42_recover_exits_deduplicates_fee_in_both_earlier_and_current_menu() {
    let mut w = recover_world("r42-dedup-menu", true);
    let recipient = [0x42u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let current_fee = 50_000_000_000_000u128; // matches current relay_fee_menu[0]
    let earlier_only = 25_000_000_000_000u128;
    {
        let mut x = w.eth.lock().unwrap();
        // Two historical events overlapping with current_fee and each other, ending on current_fee.
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[current_fee, earlier_only]], BASE + 5));
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[earlier_only, current_fee]], BASE + 8));
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[current_fee]], BASE + 10));
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res["note"].is_null(), "{res}");
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    assert_eq!(combos.len(), 3, "expected exactly 3 unique fee candidates (0, current, earlier-only): {combos:?}");
    assert_eq!((combos[0]["max_relay_fee"].as_str(), combos[0]["fee_choice"].as_u64(), combos[0]["fee_from"].is_null()), (Some("0"), Some(0), true));
    assert_eq!((combos[1]["max_relay_fee"].as_str(), combos[1]["fee_choice"].as_u64(), combos[1]["fee_from"].is_null()), (Some("50000000000000"), Some(1), true));
    assert_eq!((combos[2]["max_relay_fee"].as_str(), combos[2]["fee_choice"].is_null(), combos[2]["fee_from"].as_str()), (Some("25000000000000"), true, Some("earlier menu")));

    // Exactly 3 app_secret calls (one per unique fee), each with a distinct context.
    assert_eq!(res["wallet_calls"], 3, "{res}");
    let ctxs: std::collections::HashSet<String> = stand_in::asked()
        .into_iter()
        .filter(|(m, _)| m == "app_secret")
        .map(|(_, args)| args[2].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ctxs.len(), 3, "each unique fee must be tried once with a distinct context");

    // Exactly one eth_getLogs history read per recover_exits call.
    let menu_topic = crate::vault::relay_fee_menu_set_topic();
    let hist_reads = w
        .eth
        .lock()
        .unwrap()
        .logs_topics
        .iter()
        .filter(|&&t| t == menu_topic)
        .count();
    assert_eq!(
        hist_reads, 1,
        "expected exactly one eth_getLogs history read per recover_exits call"
    );
}

#[test]
fn r42_recover_exits_malformed_menu_log_falls_back_to_current_menu_with_note() {
    let mut w = recover_world("r42-malformed-menu", true);
    let recipient = [0x43u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let current_fee = 50_000_000_000_000u128;
    let (_, e_cur, _, leaf_cur) = r40_derive(&w, &w.pub_written, &recipient, current_fee, 0);
    {
        let mut x = w.eth.lock().unwrap();
        // Malformed RelayFeeMenuSet log: outer length = 5 but only 1 word follows (runs past end).
        let bad_data: Vec<u8> = [0x20u64, 5, 0xa0].into_iter().flat_map(eth::word_u64).collect();
        x.logs.push(json!({
            "topics": [
                hex0x(&crate::vault::relay_fee_menu_set_topic()),
                hex0x(&eth::word_address(&[0u8; 20])),
            ],
            "data": hex0x(&bad_data),
            "blockNumber": format!("0x{:x}", BASE + 5),
            "logIndex": "0x0",
            "transactionHash": format!("0x{}", "dd".repeat(32)),
        }));
        x.leaves.push(leaf_cur);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_cur], BASE + 50));
    }

    // Must NOT fail the call; falls back to current menu + 0 and says so plainly.
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 1, "current-menu exit must still be recovered: {res}");
    assert_eq!(res["found"][0]["exit_commitment"], hex0x(&e_cur));
    assert_eq!(res["found"][0]["fee_choice"], 1);
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    assert_eq!(combos.len(), 2, "fallback must try only fee 0 and current menu: {combos:?}");
    let note = res["note"].as_str().unwrap_or("");
    assert!(
        note.contains("earlier relay-fee menu were not tried") && note.contains("past data end"),
        "expected plain fallback note explaining malformed menu history, got: {res}"
    );
    assert_eq!(res["notes"].as_array().unwrap().len(), 1);
    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert!(stored["words_text"].is_null(), "malformed history must not guess current-menu words: {stored}");
    assert!(
        stored["words_note"]
            .as_str()
            .unwrap_or("")
            .contains("the relay-fee menu history could not be read in full"),
        "expected unread-history words_note: {stored}"
    );
    let st = ok(&w.b.send_back_status(stored["id"].as_str().unwrap().to_owned()));
    assert!(st["words_text"].is_null(), "{st}");
    assert_eq!(st["words_note"], stored["words_note"], "{st}");
}

#[test]
fn r42_recover_exits_get_logs_failure_falls_back_to_current_menu_with_note() {
    let mut w = recover_world("r42-getlogs-fail", true);
    let recipient = [0x44u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let current_fee = 50_000_000_000_000u128;
    let (_, e_cur, _, leaf_cur) = r40_derive(&w, &w.pub_written, &recipient, current_fee, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.fail_logs_topic.insert(
            crate::vault::relay_fee_menu_set_topic(),
            "eth_getLogs timed out on menu history".to_owned(),
        );
        x.leaves.push(leaf_cur);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_cur], BASE + 50));
    }

    // Must NOT fail the call; falls back to current menu + 0 and says so plainly.
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 1, "current-menu exit must still be recovered: {res}");
    assert_eq!(res["found"][0]["exit_commitment"], hex0x(&e_cur));
    assert_eq!(res["found"][0]["fee_choice"], 1);
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    assert_eq!(combos.len(), 2, "fallback must try only fee 0 and current menu: {combos:?}");
    let note = res["note"].as_str().unwrap_or("");
    assert!(
        note.contains("earlier relay-fee menu were not tried") && note.contains("eth_getLogs timed out on menu history"),
        "expected plain fallback note explaining eth_getLogs error, got: {res}"
    );
    assert_eq!(res["notes"].as_array().unwrap().len(), 1);
    // Menu history was not read, so current-menu words must NOT be guessed.
    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert!(stored["words_text"].is_null(), "getLogs failure must not guess current-menu words: {stored}");
    assert!(
        stored["words_note"]
            .as_str()
            .unwrap_or("")
            .contains("the relay-fee menu history could not be read in full"),
        "expected unread-history words_note: {stored}"
    );
    let st = ok(&w.b.send_back_status(stored["id"].as_str().unwrap().to_owned()));
    assert!(st["words_text"].is_null(), "{st}");
    assert_eq!(st["words_note"], stored["words_note"], "{st}");
}

// ── Round 43: send-backs on a LEZ network without receipts ─────────────

#[test]
fn r43_receipt_http_403_32601_runs_vault_check_in_same_poll_and_reaches_recorded() {
    let url = "https://r43-http-403-recorded.test/";
    lez::clear_receipt_unsupported(url);
    let mut w = world("r43-http-403-recorded", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 10));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 130;
        n.tx_blocks.insert(tx_hash, 130);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not served here"}}"#,
            )));
    }

    // Same poll: getTransactionReceipt returns HTTP 403 -> vault check runs in the same call -> recorded!
    let st = ok(&w.b.send_back_status(id));
    assert_eq!(
        (st["stage"].as_str(), st["burn_block"].as_u64(), st["leaf_index"].as_u64()),
        (Some("recorded"), Some(130), Some(0)),
        "HTTP 403 -32601 must run vault check in the same poll and reach recorded: {st}"
    );
    assert_ne!(st["busy"], true, "{st}");
    assert!(st.get("note").is_none() || st["note"].is_null(), "recorded send-back must not carry checking note: {st}");
    let asked = w.net.0.lock().unwrap().asked.clone();
    assert!(asked.iter().any(|m| m == "getTransactionReceipt"), "{asked:?}");
    assert!(!asked.iter().any(|m| m == "getAccount"), "must never read balance to decide: {asked:?}");
}

#[test]
fn r43_receipt_http_200_32601_runs_vault_check_in_same_poll_and_reaches_recorded() {
    let url = "https://r43-http-200-32601-recorded.test/";
    lez::clear_receipt_unsupported(url);
    let mut w = world("r43-http-200-32601", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 10));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    let rpc_32601 = lez::rpc_response_result(
        url,
        "getTransactionReceipt",
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}}),
    )
    .unwrap_err();
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 131;
        n.tx_blocks.insert(tx_hash, 131);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(rpc_32601));
    }

    let st = ok(&w.b.send_back_status(id));
    assert_eq!(
        (st["stage"].as_str(), st["burn_block"].as_u64(), st["leaf_index"].as_u64()),
        (Some("recorded"), Some(131), Some(0)),
        "HTTP 200 JSON-RPC -32601 must run vault check in the same poll and reach recorded: {st}"
    );
    assert_ne!(st["busy"], true, "{st}");
    let asked = w.net.0.lock().unwrap().asked.clone();
    assert!(asked.iter().any(|m| m == "getTransactionReceipt"), "{asked:?}");
    assert!(!asked.iter().any(|m| m == "getAccount"), "{asked:?}");
}

#[test]
fn r43_receipt_not_served_remembered_for_one_hour_and_rechecked_after() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let url = "https://r43-cache-one-hour.test/";
    lez::clear_receipt_unsupported(url);
    let mut w = world("r43-cache-1h", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 140;
        n.tx_blocks.insert(tx_hash.clone(), 140);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not served here"}}"#,
            )));
    }

    // Poll 1: calls getTransactionReceipt once, remembers refusal for 1 hour, runs vault check.
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "checking", "{s1}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "first poll must ask getTransactionReceipt once"
    );

    // Poll 2 (30 minutes later, within the hour): must NOT call getTransactionReceipt again.
    clock.advance_ms(30 * 60 * 1000);
    w.net.0.lock().unwrap().asked.clear();
    w.eth.lock().unwrap().seen.clear();
    let s2 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s2["stage"], "checking", "{s2}");
    assert_eq!(s2["reads"]["lez"], 0, "remembered endpoint must make 0 LEZ reads on checking poll: {s2}");
    assert!(
        !w.net.0.lock().unwrap().asked.iter().any(|m| m == "getTransactionReceipt"),
        "second poll within the hour must skip getTransactionReceipt"
    );
    assert!(!w.eth.lock().unwrap().seen.is_empty(), "vault check must still run on skipped-receipt poll");

    // Poll 3 (after the hour passes): MUST call getTransactionReceipt again.
    clock.advance_ms(30 * 60 * 1000);
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        // Now the endpoint serves a receipt saying applied!
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 50 } }));
    }
    let s3 = ok(&w.b.send_back_status(id));
    assert_eq!(s3["stage"], "burned", "poll after 1 hour must re-ask getTransactionReceipt: {s3}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "must call getTransactionReceipt again once the hour passes"
    );
    assert!(
        !lez::receipt_is_known_unsupported(url, clock.now_ms()),
        "a receipt must clear / never be remembered as not served"
    );
}

#[test]
fn r43_malformed_receipt_runs_vault_check_and_reaches_recorded() {
    let url = "https://r43-malformed-vault.test/";
    lez::clear_receipt_unsupported(url);
    let mut w = world("r43-malformed-vault", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 10));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 155;
        n.tx_blocks.insert(tx_hash.clone(), 155);
        n.tx_receipts.insert(tx_hash, json!({ "fee": { "gas_exec": 1 } }));
    }

    let st = ok(&w.b.send_back_status(id));
    assert_eq!(
        (st["stage"].as_str(), st["leaf_index"].as_u64()),
        (Some("recorded"), Some(0)),
        "malformed receipt must run vault check in the same poll and reach recorded: {st}"
    );
    assert!(
        !lez::receipt_is_known_unsupported(url, crate::retry::clock::now_ms()),
        "malformed receipt must not be remembered as not served"
    );
}

#[test]
fn r43_receipt_http_503_backs_off_and_is_not_remembered() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let url = "https://r43-http-503.test/";
    lez::clear_receipt_unsupported(url);
    let mut w = world("r43-http-503", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let e = util::hex32(plan["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf = exit_leaf(&cfg, &[0; 20], DENOM, &e);
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 10));
        x.leaves = vec![leaf];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 160;
        n.tx_blocks.insert(tx_hash.clone(), 160);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url,
                "getTransactionReceipt",
                503,
                Some(5),
                "",
            )));
    }

    // 503 backs off as today (does NOT fall through to vault check, does NOT remember url).
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "checking", "503 must stay checking with backoff: {s1}");
    assert_eq!(s1["busy"], true, "503 must set busy=true: {s1}");
    assert!(s1["note"].is_string(), "{s1}");
    assert!(
        !lez::receipt_is_known_unsupported(url, clock.now_ms()),
        "503 must never be remembered as not served"
    );

    // Advance past backoff -> next poll calls getTransactionReceipt again and succeeds.
    clock.advance_s(10);
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 50 } }));
    }
    let s2 = ok(&w.b.send_back_status(id));
    assert_eq!(s2["stage"], "recorded", "{s2}");
    assert!(
        w.net.0.lock().unwrap().asked.iter().any(|m| m == "getTransactionReceipt"),
        "next poll after 503 backoff must call getTransactionReceipt again"
    );
}

#[test]
fn r43_receipt_not_served_note_differs_with_and_without_committee_gate() {
    let tx_hash = "cd".repeat(32);

    // Case A: bridge WITHOUT a committee gate (v5: probe_committee_gate returns None).
    let url_no_gate = "https://r43-note-no-gate.test/";
    lez::clear_receipt_unsupported(url_no_gate);
    let mut w_no_gate = world("r43-note-no-gate", "bridge-test-network-v5");
    w_no_gate.net.0.lock().unwrap().url = Some(url_no_gate.into());
    w_no_gate.eth.lock().unwrap().checkpoint_tip_id = None;
    let plan_a = ok(&w_no_gate.b.send_back_plan(
        "ETH".into(),
        "0".into(),
        format!("Public/{}", w_no_gate.acct),
        w_no_gate.code.clone(),
    ));
    let id_a = plan_a["id"].as_str().unwrap().to_owned();
    ok(&w_no_gate.b.send_back_submit(id_a.clone(), "0xabcd".into()));
    {
        let mut n = w_no_gate.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 170;
        n.tx_blocks.insert(tx_hash.clone(), 170);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url_no_gate,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not served here"}}"#,
            )));
    }
    let sa = ok(&w_no_gate.b.send_back_status(id_a.clone()));
    assert_eq!(sa["stage"], "checking", "{sa}");
    assert_ne!(sa["busy"], true, "{sa}");
    let note_a = sa["note"].as_str().expect("no-gate checking record must carry plain note");
    assert_eq!(note_a, RECEIPT_UNSUPPORTED_NOTE_NO_GATE);
    assert!(
        note_a.to_ascii_lowercase().contains("doesn't report whether a transaction applied")
            && note_a.to_ascii_lowercase().contains("waits for ethereum to record the burn")
            && note_a.to_ascii_lowercase().contains("stays at this step"),
        "no-gate note must explain both vault wait and non-applied burn staying at this step: {note_a}"
    );
    assert!(!note_a.to_ascii_lowercase().contains("balance"), "note must never mention balance: {note_a}");
    assert!(!crate::retry::has_raw_error_details(note_a), "note must stay plain: {note_a}");
    assert!(
        !w_no_gate.net.0.lock().unwrap().asked.iter().any(|m| m == "getAccount"),
        "must never read balance"
    );
    // send_backs() list view also carries the record's note.
    let list_a = ok(&w_no_gate.b.send_backs());
    assert_eq!(list_a["send_backs"][0]["note"], RECEIPT_UNSUPPORTED_NOTE_NO_GATE);

    // Case B: bridge WITH a committee gate (probe_committee_gate returns Some).
    let url_gate = "https://r43-note-with-gate.test/";
    lez::clear_receipt_unsupported(url_gate);
    let mut w_gate = world("r43-note-with-gate", "bridge-test-network-v5");
    w_gate.net.0.lock().unwrap().url = Some(url_gate.into());
    w_gate.eth.lock().unwrap().checkpoint_tip_id = Some(100);
    let plan_b = ok(&w_gate.b.send_back_plan(
        "ETH".into(),
        "0".into(),
        format!("Public/{}", w_gate.acct),
        w_gate.code.clone(),
    ));
    let id_b = plan_b["id"].as_str().unwrap().to_owned();
    ok(&w_gate.b.send_back_submit(id_b.clone(), "0xabcd".into()));
    {
        let mut n = w_gate.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 175;
        n.tx_blocks.insert(tx_hash, 175);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url_gate,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not served here"}}"#,
            )));
    }
    let sb = ok(&w_gate.b.send_back_status(id_b.clone()));
    assert_eq!(sb["stage"], "checking", "{sb}");
    assert_ne!(sb["busy"], true, "{sb}");
    let note_b = sb["note"].as_str().expect("gated checking record must carry plain note");
    assert_eq!(note_b, RECEIPT_UNSUPPORTED_NOTE_GATE);
    assert!(
        note_b.to_ascii_lowercase().contains("doesn't report whether a transaction applied")
            && note_b.to_ascii_lowercase().contains("waits for ethereum to record the burn"),
        "gated note must explain vault wait: {note_b}"
    );
    assert!(
        !note_b.to_ascii_lowercase().contains("stays at this step"),
        "gated bridge can revert via committee gate and must not add no-gate clause: {note_b}"
    );
    assert!(!note_b.to_ascii_lowercase().contains("balance"), "{note_b}");
    assert!(!crate::retry::has_raw_error_details(note_b), "{note_b}");
    assert!(
        !w_gate.net.0.lock().unwrap().asked.iter().any(|m| m == "getAccount"),
        "must never read balance"
    );

    // Once the committee gate passes block 175 without the leaf, it settles cleanly to reverted.
    w_gate.eth.lock().unwrap().checkpoint_tip_id = Some(176);
    let sb2 = ok(&w_gate.b.send_back_status(id_b));
    assert_eq!(sb2["stage"], "reverted", "{sb2}");
    assert!(sb2.get("note").is_none() || sb2["note"].is_null(), "{sb2}");
}

#[test]
fn r43_recover_exits_falls_through_to_vault_evidence_when_receipts_not_served() {
    let url = "https://r43-recover-403.test/";
    lez::clear_receipt_unsupported(url);
    let mut w = recover_world("r43-recover-403", true);
    w.net.0.lock().unwrap().url = Some(url.into());
    let d = w.b.cfg.deployment.clone();
    let recipient = [0x51u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    let (_, e_vault, nf_vault, leaf_vault) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    let (_, e_lez_only, nf_lez_only, leaf_lez_only) = r40_derive(&w, &w.pub_written, &recipient, 0, 1);
    let blk_vault = w.genesis + 4;
    let blk_lez_only = w.genesis + 6;
    let tx_vault = "11".repeat(32);
    let tx_lez_only = "22".repeat(32);

    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf_vault], &[leaf_vault], BASE + 10));
        x.leaves = vec![leaf_vault];
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.blocks.insert(blk_vault, r40_lez_block(&w.config_pda, &e_vault));
        n.blocks.insert(blk_lez_only, r40_lez_block(&w.config_pda, &e_lez_only));
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not served here"}}"#,
            )));
    }
    let make_sb = |id: &str, e: [u8; 32], nf: [u8; 32], leaf: [u8; 32], ki: u64, burn_tx: &str, blk: u64| {
        json!({
            "id": id,
            "created": util::now_ms(),
            "deployment": d.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": d.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 0,
            "max_relay_fee": "0",
            "withdraw_fee": "0",
            "key_index": ki,
            "index_key": format!("sendback/{}/{}/{}/{}/0", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient)),
            "exit_commitment": hex0x(&e),
            "release_nullifier": hex0x(&nf),
            "exit_leaf": hex0x(&leaf),
            "words_text": "test",
            "burn_tx": burn_tx,
            "burn_block": blk,
            "scanned_to": blk,
            "stage": "reverted",
        })
    };
    let sb_vault = make_sb("sb-r43-vault", e_vault, nf_vault, leaf_vault, 0, &tx_vault, blk_vault);
    let sb_lez = make_sb("sb-r43-lez", e_lez_only, nf_lez_only, leaf_lez_only, 1, &tx_lez_only, blk_lez_only);
    {
        let mut all = w.b.store().load().unwrap();
        all["send_backs"] = json!([sb_vault, sb_lez.clone()]);
        w.b.store().save(&all).unwrap();
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    let repaired = res["repaired"].as_array().unwrap();
    assert_eq!(repaired.len(), 1, "vault-leaf send-back must still be repaired when receipts are 403: {res}");
    assert_eq!(repaired[0]["id"], "sb-r43-vault");
    let stored = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    assert_eq!(stored[0]["stage"], "burned");
    assert_eq!(stored[1], sb_lez, "reverted send-back without vault leaf or receipt stays untouched");
}

#[test]
fn r43_recover_exits_lez_unreadable_never_adds_exit_next_and_send_back_plan_still_refuses() {
    let mut w = recover_world("r43-lez-unreadable-exit-next", true);
    let d = w.b.cfg.deployment.clone();
    let recipient = [0x52u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let code = WithdrawTo {
        chain_id: d.chain_id,
        vault: d.vault,
        recipient,
        fee_choice: 0,
    }
    .encode();

    let (_, _, _, leaf0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    let (_, _, _, leaf2) = r40_derive(&w, &w.pub_written, &recipient, 0, 2);
    let sb_key = format!(
        "sendback/{}/{}/{}/{}/0",
        w.pub_written,
        eth::addr_hex(&[0u8; 20]),
        DENOM,
        eth::addr_hex(&recipient)
    );
    let rdm_key = format!(
        "exit/{}/{}/{}/{}/0",
        w.acct,
        eth::addr_hex(&[0u8; 20]),
        DENOM,
        eth::addr_hex(&recipient)
    );

    // Ethereum has 1 recorded exit (index 0); LEZ Config counts 2 burns (1 unrecorded on LEZ).
    {
        let mut x = w.eth.lock().unwrap();
        x.eth_burns = 1;
        x.logs.push(update_log(0, &[leaf0], &[leaf0], BASE + 10));
        x.leaves = vec![leaf0];
    }
    {
        let mut n = w.net.0.lock().unwrap();
        n.accounts.insert(
            lez::b58(&w.config_pda),
            json!({ "nonce": 0, "data": { "actor_states": { d.bridge_program.clone(): bytes_json(&config_bytes(&d, 2)) } } }),
        );
        n.fail_next
            .entry("getLastBlockId".into())
            .or_default()
            .push_back(Some(Problem::new("refused", "Logos endpoint down for test".into())));
    }

    // 1. Empty state + LEZ unreadable: recovers vault exit 0, adds NO exit_next key, explains why.
    let res1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res1["added"], 1, "{res1}");
    let note1 = res1["note"].as_str().unwrap_or("");
    assert!(
        note1
            .to_ascii_lowercase()
            .contains("new exit key indexes were not saved because logos could not be read")
            && note1.to_ascii_lowercase().contains("run recovery again once logos answers"),
        "expected plain note about unsaved new exit_next indexes: {res1}"
    );
    let st1 = w.b.wstate().unwrap();
    assert!(
        st1["exit_next"].get(&sb_key).is_none(),
        "recover_exits with LEZ unreadable must NOT create sendback exit_next key: {st1}"
    );
    assert!(
        st1["exit_next"].get(&rdm_key).is_none(),
        "recover_exits with LEZ unreadable must NOT create exit exit_next key: {st1}"
    );

    // 2. Once LEZ answers (still with lez_burns=2 > eth_burns=1), send_back_plan MUST still refuse!
    let plan_raw: Value = serde_json::from_str(
        &w.b.send_back_plan("ETH".into(), "0".into(), w.pub_written.clone(), code),
    )
    .unwrap();
    assert_eq!(plan_raw["success"], false, "send_back_plan must fail while Logos has unrecorded burns: {plan_raw}");
    let plan_err = plan_raw["error"].as_str().unwrap_or("");
    assert!(
        plan_err.contains("burns Ethereum hasn't recorded yet"),
        "send_back_plan must still refuse while Logos has unrecorded burns: {plan_err}"
    );

    // 3. When an exit_next key ALREADY exists, LEZ-unreadable recover_exits raises ONLY the
    //    existing key and still never creates the absent key.
    {
        let mut st = w.b.wstate().unwrap();
        st["exit_next"][&sb_key] = json!(1);
        w.b.put_wstate(&st).unwrap();
    }
    {
        let mut x = w.eth.lock().unwrap();
        x.leaves.push(leaf2);
        let all = x.leaves.clone();
        x.logs.push(update_log(1, &all, &[leaf2], BASE + 20));
    }
    w.net
        .0
        .lock()
        .unwrap()
        .fail_next
        .entry("getLastBlockId".into())
        .or_default()
        .push_back(Some(Problem::new("refused", "Logos endpoint down again".into())));
    let res2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res2["added"], 1, "{res2}");
    let st2 = w.b.wstate().unwrap();
    assert_eq!(
        st2["exit_next"][&sb_key], 3,
        "already-existing exit_next key must still be raised past index 2: {st2}"
    );
    assert!(
        st2["exit_next"].get(&rdm_key).is_none(),
        "absent exit_next key must still not be created while Logos is unreadable: {st2}"
    );

    // 4. Once LEZ is readable, recover_exits creates/raises both keys as today.
    let res3 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res3["note"].is_null(), "{res3}");
    let st3 = w.b.wstate().unwrap();
    assert_eq!(st3["exit_next"][&sb_key], 3, "{st3}");
    assert_eq!(st3["exit_next"][&rdm_key], 3, "{st3}");
}

// ── Round 44: review fixes for relay-fee menu history in burn recovery ──

#[test]
fn r44_recover_exits_moved_fee_position_writes_null_words_text_and_note() {
    let mut w = recover_world("r44-moved-words", true);
    let recipient = [0x61u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let moved_fee = 25_000_000_000_000u128;
    let stable_fee = 35_000_000_000_000u128;
    let other_fee = 15_000_000_000_000u128;
    let (_k1, e_moved, _nf1, leaf_moved) = r40_derive(&w, &w.pub_written, &recipient, moved_fee, 0);
    let (_k2, e_stable, _nf2, leaf_stable) = r40_derive(&w, &w.pub_written, &recipient, stable_fee, 0);
    {
        let mut x = w.eth.lock().unwrap();
        // Event 1: moved_fee at pos 0, stable_fee at pos 1.
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[moved_fee, stable_fee]], BASE + 5));
        // Event 2: stable_fee STILL at pos 1 (choice 2), moved_fee moved to pos 2.
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[other_fee, stable_fee, moved_fee]], BASE + 10));
        // Event 3: current menu.
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[50_000_000_000_000]], BASE + 15));
        x.leaves.extend([leaf_moved, leaf_stable]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_moved, leaf_stable], BASE + 50));
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res["note"].is_null(), "{res}");
    assert_eq!(res["added"], 2, "{res}");

    let sbs = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    let rec_moved = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_moved)).unwrap();
    let rec_stable = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_stable)).unwrap();

    // Value that moved position between events: words_text is null with plain note.
    assert!(rec_moved["words_text"].is_null(), "moved fee must have words_text: null: {rec_moved}");
    let note = rec_moved["words_note"].as_str().unwrap_or("");
    assert!(
        note.to_ascii_lowercase().contains("compare words") && note.to_ascii_lowercase().contains("rebuilt"),
        "expected plain note that compare words can't be rebuilt: {rec_moved}"
    );
    let st_moved = ok(&w.b.send_back_status(rec_moved["id"].as_str().unwrap().to_owned()));
    assert!(st_moved["words_text"].is_null(), "{st_moved}");
    assert_eq!(st_moved["words_note"], rec_moved["words_note"], "{st_moved}");

    // Value that stayed at position 1 in every event listing it: words_text uses choice 2.
    let expected_stable_words = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 2,
        }
        .digest(),
    );
    assert_eq!(rec_stable["words_text"], expected_stable_words, "{rec_stable}");
    assert!(rec_stable["words_note"].is_null(), "{rec_stable}");
    let st_stable = ok(&w.b.send_back_status(rec_stable["id"].as_str().unwrap().to_owned()));
    assert_eq!(st_stable["words_text"], expected_stable_words, "{st_stable}");
    assert!(st_stable["words_note"].is_null(), "{st_stable}");
}

#[test]
fn r44_recover_exits_pruned_rpc_history_checks_missing_event_mismatch_and_full_history() {
    let mut w = recover_world("r44-pruned-rpc", true);
    let recipient = [0x62u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    // 1. No RelayFeeMenuSet event at all for a token whose current menu is non-empty -> plain note.
    w.eth.lock().unwrap().logs.clear();
    let res_none = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    let note_none = res_none["note"].as_str().unwrap_or("");
    assert!(
        note_none.contains("earlier relay-fee menu may not have been tried")
            && note_none.contains("log history looks incomplete"),
        "missing event for non-empty current menu must emit incomplete-history note: {res_none}"
    );
    // Limit text 2 documents what is and isn't detected.
    let limit1 = res_none["limits"][1].as_str().unwrap_or("");
    assert!(
        limit1.contains("log history looks incomplete") && limit1.contains("not detected"),
        "limit text 2 must explain what is and isn't detected: {limit1}"
    );

    // 2. Last RelayFeeMenuSet event differs from the current menu ([25e12] vs [50e12]) -> plain note.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[25_000_000_000_000]], BASE + 5));
    }
    let res_mismatch = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    let note_mismatch = res_mismatch["note"].as_str().unwrap_or("");
    assert!(
        note_mismatch.contains("earlier relay-fee menu may not have been tried")
            && note_mismatch.contains("log history looks incomplete"),
        "mismatched latest event must emit incomplete-history note: {res_mismatch}"
    );

    // 3. Full history whose last event equals the current menu -> no note.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[50_000_000_000_000]], BASE + 10));
    }
    let res_full = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res_full["note"].is_null(), "full history matching current menu must emit no note: {res_full}");
    assert!(res_full["notes"].as_array().unwrap().is_empty(), "{res_full}");
}

#[test]
fn r44_recover_exits_rejects_invalid_vault_menus_and_allows_fewer_denoms() {
    let recipient = [0x63u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    // 1. Inner list of 5 -> malformed, falls back to current menu + 0 with note.
    {
        let mut w = recover_world("r44-inner-5", true);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[1, 2, 3, 4, 5]], BASE + 5));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let combos = res["scanned"]["combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 2, "must fall back to fee 0 + current menu: {combos:?}");
        let note = res["note"].as_str().unwrap_or("");
        assert!(note.contains("earlier relay-fee menu were not tried") && note.contains("more than 4"), "{res}");
    }

    // 2. Fee 0 inside a menu -> malformed, falls back with note.
    {
        let mut w = recover_world("r44-zero-in-menu", true);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[0, 25_000_000_000_000]], BASE + 5));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let combos = res["scanned"]["combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 2, "must fall back to fee 0 + current menu: {combos:?}");
        let note = res["note"].as_str().unwrap_or("");
        assert!(note.contains("earlier relay-fee menu were not tried") && note.contains("fee 0"), "{res}");
    }

    // 3. Repeated value in one inner list -> malformed, falls back with note.
    {
        let mut w = recover_world("r44-dup-in-menu", true);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[25_000_000_000_000, 25_000_000_000_000]], BASE + 5));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let combos = res["scanned"]["combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 2, "must fall back to fee 0 + current menu: {combos:?}");
        let note = res["note"].as_str().unwrap_or("");
        assert!(note.contains("earlier relay-fee menu were not tried") && note.contains("more than once"), "{res}");
    }

    // 4. Earlier event with fewer denominations than today is read fine (not malformed).
    {
        let mut w = recover_world("r44-fewer-denoms", true);
        let denom1 = DENOM * 10;
        let earlier_fee = 25_000_000_000_000u128;
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [
                        { "value": DENOM.to_string(), "relay_fee_menu": [{ "value": "50000000000000" }], "withdraw_fee": "0" },
                        { "value": denom1.to_string(), "relay_fee_menu": [{ "value": "100000000000000" }], "withdraw_fee": "0" }
                    ]
                }]
            }),
        ));
        let (_k, e0, _nf, leaf0) = r40_derive(&w, &w.pub_written, &recipient, earlier_fee, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            // Earlier event had only 1 denomination (before denom1 was appended).
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[earlier_fee]], BASE + 5));
            // Later event has both denominations matching current menu.
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[50_000_000_000_000], &[100_000_000_000_000]], BASE + 10));
            x.leaves.push(leaf0);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf0], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert!(res["note"].is_null(), "earlier event with fewer denominations must not fail or warn: {res}");
        assert_eq!(res["added"], 1, "{res}");
        assert_eq!(res["found"][0]["exit_commitment"], hex0x(&e0), "{res}");
        assert_eq!(res["found"][0]["fee_from"], "earlier menu", "{res}");
    }
}

#[test]
fn r44_recover_exits_caps_earlier_values_at_16_newest_with_note() {
    let mut w = recover_world("r44-cap-16", true);
    let recipient = [0x64u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    // 20 distinct earlier fees across 5 events (4 per event): oldest 1_000..=4_000, newest 17_000..=20_000.
    // The 16 newest are 5_000..=20_000; the 4 oldest (1_000..=4_000) must be skipped.
    let fee_16th_newest = 5_000u128;
    let fee_oldest = 1_000u128;
    let (_k_in, e_in, _nf_in, leaf_in) = r40_derive(&w, &w.pub_written, &recipient, fee_16th_newest, 0);
    let (_k_out, _e_out, _nf_out, leaf_out) = r40_derive(&w, &w.pub_written, &recipient, fee_oldest, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        for batch in 0u128..5 {
            let base = batch * 4 + 1;
            let fees = [base * 1_000, (base + 1) * 1_000, (base + 2) * 1_000, (base + 3) * 1_000];
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&fees], BASE + 5 + batch as u64));
        }
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[50_000_000_000_000]], BASE + 20));
        x.leaves.extend([leaf_in, leaf_out]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_in, leaf_out], BASE + 50));
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    // 1 (fee 0) + 1 (current menu) + 16 (newest earlier values) = 18 combinations.
    assert_eq!(combos.len(), 18, "expected 0 + current + 16 newest earlier fees: {combos:?}");
    let earlier_fees: Vec<u128> = combos
        .iter()
        .filter(|c| c["fee_from"] == "earlier menu")
        .map(|c| c["max_relay_fee"].as_str().unwrap().parse::<u128>().unwrap())
        .collect();
    assert_eq!(earlier_fees.len(), 16, "expected exactly 16 earlier-menu fees: {earlier_fees:?}");
    for expected in (5u128..=20).map(|i| i * 1_000) {
        assert!(earlier_fees.contains(&expected), "expected newest fee {expected} to be tried: {earlier_fees:?}");
    }
    for skipped in (1u128..=4).map(|i| i * 1_000) {
        assert!(!earlier_fees.contains(&skipped), "oldest fee {skipped} must be skipped: {earlier_fees:?}");
    }
    // Exit under the 16th-newest fee is found; exit under the oldest (skipped) fee is not.
    assert_eq!(res["added"], 1, "{res}");
    assert_eq!(res["found"][0]["exit_commitment"], hex0x(&e_in), "{res}");
    let note = res["note"].as_str().unwrap_or("");
    assert!(
        note.contains("16") && note.contains("newest") && note.contains("4 older values were skipped"),
        "expected plain cap note explaining 16 newest tried and 4 skipped: {res}"
    );
}

#[test]
fn r44_recover_exits_approval_prompt_makes_no_history_read() {
    let mut w = recover_world("r44-no-hist-before-approval", false);
    let recipient = [0x65u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let dests = json!([recipient_hex]).to_string();

    // Unapproved RFP022/exit must return the approval prompt without reading menu history logs.
    let need = ok(&w.b.recover_exits(w.pub_written.clone(), dests.clone(), "20".into()));
    assert_eq!(need["needs"], "secret", "{need}");
    assert_eq!(need["request"]["scope"], "RFP022/exit", "{need}");
    let topics_before = w.eth.lock().unwrap().logs_topics.clone();
    assert!(
        topics_before.is_empty(),
        "approval prompt must make zero eth_getLogs reads (no history read), got: {topics_before:?}"
    );

    // Once approved, history is read once.
    *w.exit_granted.lock().unwrap() = true;
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), dests, "20".into()));
    assert!(res["note"].is_null(), "{res}");
    let menu_topic = crate::vault::relay_fee_menu_set_topic();
    let hist_reads = w.eth.lock().unwrap().logs_topics.iter().filter(|&&t| t == menu_topic).count();
    assert_eq!(hist_reads, 1, "expected exactly 1 menu-history read once approved");
}

#[test]
fn r44_recover_exits_partial_registry_with_readable_logs() {
    let recipient = [0x66u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    // Case A: partial registry WITH `problems` reason + readable logs for ETH (earlier + latest menu).
    {
        let mut w = recover_world("r44-partial-logs-why", true);
        let earlier_fee = 25_000_000_000_000u128;
        let cur1 = 50_000_000_000_000u128;
        let cur2 = 75_000_000_000_000u128;
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "problems": ["Ethereum vault: timed out reading relay_fee_menu"],
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [],
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let (_k1, e_cur2, _nf1, leaf_cur2) = r40_derive(&w, &w.pub_written, &recipient, cur2, 0);
        let (_k2, e_earlier, _nf2, leaf_earlier) = r40_derive(&w, &w.pub_written, &recipient, earlier_fee, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[earlier_fee]], BASE + 5));
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[cur1, cur2]], BASE + 10));
            x.leaves.extend([leaf_cur2, leaf_earlier]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_cur2, leaf_earlier], BASE + 50));
        }

        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let combos = res["scanned"]["combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 4, "expected 0 + latest[0..2] + earlier: {combos:?}");
        assert_eq!((combos[0]["max_relay_fee"].as_str(), combos[0]["fee_choice"].as_u64(), combos[0]["fee_from"].is_null()), (Some("0"), Some(0), true));
        assert_eq!((combos[1]["max_relay_fee"].as_str(), combos[1]["fee_choice"].is_null(), combos[1]["fee_from"].is_null()), (Some("50000000000000"), true, true));
        assert_eq!((combos[2]["max_relay_fee"].as_str(), combos[2]["fee_choice"].is_null(), combos[2]["fee_from"].is_null()), (Some("75000000000000"), true, true));
        assert_eq!((combos[3]["max_relay_fee"].as_str(), combos[3]["fee_choice"].is_null(), combos[3]["fee_from"].as_str()), (Some("25000000000000"), true, Some("earlier menu")));

        let found = res["found"].as_array().unwrap();
        assert_eq!(found.len(), 2, "{res}");
        let f_cur2 = found.iter().find(|f| f["exit_commitment"] == hex0x(&e_cur2)).unwrap();
        assert!(f_cur2["fee_choice"].is_null(), "partial mode must leave unconfirmed fee_choice null: {f_cur2}");
        assert!(f_cur2["fee_from"].is_null(), "latest event value must not be labelled earlier menu: {f_cur2}");
        let f_earlier = found.iter().find(|f| f["exit_commitment"] == hex0x(&e_earlier)).unwrap();
        assert!(f_earlier["fee_choice"].is_null(), "{f_earlier}");
        assert_eq!(f_earlier["fee_from"], "earlier menu", "{f_earlier}");

        let sbs = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let sb_cur2 = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_cur2)).unwrap();
        assert!(sb_cur2["fee_choice"].is_null(), "partial mode must store fee_choice: null: {sb_cur2}");
        assert!(
            sb_cur2["words_text"].is_null(),
            "partial mode must withhold compare words for non-zero menu fees: {sb_cur2}"
        );
        assert_eq!(sb_cur2["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{sb_cur2}");
        let sb_earlier = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_earlier)).unwrap();
        assert!(
            sb_earlier["words_text"].is_null(),
            "partial mode must withhold compare words for earlier-menu fees: {sb_earlier}"
        );
        assert_eq!(sb_earlier["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{sb_earlier}");
        let note = res["note"].as_str().unwrap_or("");
        assert!(
            note.contains("timed out reading relay_fee_menu") && note.contains("vault logs were tried"),
            "expected partial-registry note with reason and vault logs: {res}"
        );
    }

    // Case B: partial registry WITHOUT problems/status_note + readable logs for ETH.
    {
        let mut w = recover_world("r44-partial-logs-nowhy", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [],
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let combos = res["scanned"]["combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 2, "{combos:?}");
        assert!(combos[1]["fee_choice"].is_null(), "partial mode must leave unconfirmed fee_choice null: {combos:?}");
        assert!(combos[1]["fee_from"].is_null());
        let note = res["note"].as_str().unwrap_or("");
        assert!(
            note.contains("could not be read directly") && note.contains("vault logs were tried"),
            "expected partial-registry note without reason for readable logs: {res}"
        );
    }

    // Case C: partial registry with readable logs ONLY for an unrelated token NOT being scanned ->
    // has_hist_fees must look at the scanned token(s), NOT any token!
    {
        let mut w = recover_world("r44-partial-other-token", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "problems": ["Ethereum vault: call failed"],
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [],
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            // Log for an unrelated ERC-20 token [0xab; 20], NOT ETH ([0; 20]).
            x.logs.push(relay_fee_menu_log(&[0xabu8; 20], &[&[99_000_000_000_000]], BASE + 5));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let combos = res["scanned"]["combinations"].as_array().unwrap();
        assert_eq!(combos.len(), 1, "only fee 0 must be scanned for ETH: {combos:?}");
        let note = res["note"].as_str().unwrap_or("");
        assert!(
            note.contains("Only fee 0 (self-relay) was tried") && note.contains("call failed"),
            "unrelated token's logs must not flip has_hist_fees to true: {res}"
        );

        // Same check without `problems` (exercises the `(_, false)` branch).
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [],
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let res2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let note2 = res2["note"].as_str().unwrap_or("");
        assert!(
            note2.contains("Only fee 0 (self-relay) was tried") && note2.contains("registry is partial"),
            "expected partial-registry fee-0 note without reason: {res2}"
        );
    }

    // Case D (R46): partial registry with TWO scanned tokens where ETH has logs and USDC does not ->
    // note says "menus from vault logs were tried" ONLY for ETH and "only fee 0" for USDC.
    {
        let mut w = recover_world("r46-partial-mixed-tokens", true);
        let usdc_addr = util::eth_address("0xAc207b9Bfebf3eF7C26297eA6AbaDeEcCC4Aa71e").unwrap();
        let usdc_denom = 100_000_000u128;
        let usdc_def = lez::b58(&sha256(&[b"r46-partial-usdc-def"]));
        w.b.cfg.deployment.tokens.push(config::Token {
            eth_token: usdc_addr,
            symbol: "USDC".into(),
            decimals: 6,
            definition: usdc_def,
            denoms: vec![usdc_denom],
        });
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "problems": ["Ethereum vault: timed out"],
                "tokens": [
                    {
                        "symbol": "ETH",
                        "denoms": [{ "value": DENOM.to_string(), "relay_fee_menu": [], "withdraw_fee": "0" }]
                    },
                    {
                        "symbol": "USDC",
                        "denoms": [{ "value": usdc_denom.to_string(), "relay_fee_menu": [], "withdraw_fee": "0" }]
                    }
                ]
            }),
        ));
        // Only ETH has logs (seeded by recover_world); USDC has no logs.
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        let note = res["note"].as_str().unwrap_or("");
        assert!(
            note.contains("menus from vault logs were tried for ETH")
                && note.contains("only fee 0 (self-relay) was tried for USDC"),
            "partial-registry note must name only tokens with logs for vault-log menus: {res}"
        );
    }
}

#[test]
fn r44_recover_exits_erc20_token_earlier_menu_with_left_padded_topic1() {
    let mut w = recover_world("r44-erc20-topic1", true);
    let recipient = [0x67u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let erc20 = util::eth_address("0xAc207b9Bfebf3eF7C26297eA6AbaDeEcCC4Aa71e").unwrap();
    let usdc_denom = 100_000_000u128; // 100 USDC (6 decimals)
    let usdc_earlier = 250_000u128; // 0.25 USDC at pos 0 (choice 1)
    let usdc_current = 500_000u128; // 0.50 USDC
    let usdc_def = lez::b58(&sha256(&[b"r44-usdc-def"]));
    w.b.cfg.deployment.tokens.push(config::Token {
        eth_token: erc20,
        symbol: "USDC".into(),
        decimals: 6,
        definition: usdc_def.clone(),
        denoms: vec![usdc_denom],
    });
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [
                {
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [{ "value": "50000000000000" }],
                        "withdraw_fee": "0"
                    }]
                },
                {
                    "symbol": "USDC",
                    "denoms": [{
                        "value": usdc_denom.to_string(),
                        "relay_fee_menu": [{ "value": usdc_current.to_string() }],
                        "withdraw_fee": "0"
                    }]
                }
            ]
        }),
    ));

    // Derive an ERC-20 exit made under the earlier menu fee.
    let ctx = wallet::exit_context(&w.cfg_id, &erc20, usdc_denom, &recipient, usdc_earlier);
    let k = r40_exit_secret(&w.pub_written, &to_hex(&ctx), 0);
    let e = wallet::exit_commitment(&k, &recipient, &erc20, usdc_denom, usdc_earlier, &w.cfg_id);
    let leaf = exit_leaf(&w.cfg_id, &erc20, usdc_denom, &e);

    // Explicit left-padded 32-byte topic1 (12 zero bytes + 20-byte ERC-20 address).
    let padded_topic1 = format!("0x{}{}", "00".repeat(12), to_hex(&erc20));
    assert_eq!(padded_topic1.len(), 66);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(json!({
            "topics": [
                "0xa2ddd0ed6114dd390b140e3c3c23a7395068ba87a1642603afa839ca8102926f",
                padded_topic1,
            ],
            "data": hex0x(&encode_relay_fee_menus(&[&[usdc_earlier]])),
            "blockNumber": format!("0x{:x}", BASE + 5),
            "logIndex": "0x0",
            "transactionHash": format!("0x{}", "ee".repeat(32)),
        }));
        x.logs.push(json!({
            "topics": [
                "0xa2ddd0ed6114dd390b140e3c3c23a7395068ba87a1642603afa839ca8102926f",
                padded_topic1,
            ],
            "data": hex0x(&encode_relay_fee_menus(&[&[usdc_current]])),
            "blockNumber": format!("0x{:x}", BASE + 10),
            "logIndex": "0x0",
            "transactionHash": format!("0x{}", "ef".repeat(32)),
        }));
        x.leaves.push(leaf);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf], BASE + 50));
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res["note"].is_null(), "{res}");
    assert_eq!(res["added"], 1, "{res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    assert_eq!(found[0]["symbol"], "USDC", "{res}");
    assert_eq!(found[0]["denom"], usdc_denom.to_string(), "{res}");
    assert_eq!(found[0]["exit_commitment"], hex0x(&e), "{res}");
    assert!(found[0]["fee_choice"].is_null(), "{res}");
    assert_eq!(found[0]["fee_from"], "earlier menu", "{res}");
    assert_eq!(found[0]["max_relay_fee"], usdc_earlier.to_string(), "{res}");

    // ETH combinations must not pick up USDC's earlier menu fee.
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    let eth_fees: Vec<&str> = combos
        .iter()
        .filter(|c| c["symbol"] == "ETH")
        .map(|c| c["max_relay_fee"].as_str().unwrap())
        .collect();
    assert_eq!(eth_fees, vec!["0", "50000000000000"], "{combos:?}");
    let usdc_fees: Vec<&str> = combos
        .iter()
        .filter(|c| c["symbol"] == "USDC")
        .map(|c| c["max_relay_fee"].as_str().unwrap())
        .collect();
    assert_eq!(usdc_fees, vec!["0", "500000", "250000"], "{combos:?}");

    // Stored record has the ERC-20 address and choice-1 compare words.
    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(stored["eth_token"], eth::addr_hex(&erc20), "{stored}");
    let expected_words = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 1,
        }
        .digest(),
    );
    assert_eq!(stored["words_text"], expected_words, "{stored}");
    assert!(stored["words_note"].is_null(), "{stored}");

    // Even with two tokens, only one eth_getLogs history scan was made.
    let menu_topic = crate::vault::relay_fee_menu_set_topic();
    let hist_reads = w.eth.lock().unwrap().logs_topics.iter().filter(|&&t| t == menu_topic).count();
    assert_eq!(hist_reads, 1, "one history log read must cover all tokens");
}

#[test]
fn r44_recover_exits_two_denoms_earlier_fee_only_on_index_1() {
    let mut w = recover_world("r44-two-denoms-idx1", true);
    let recipient = [0x68u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let denom0 = DENOM;
    let denom1 = DENOM * 10;
    let cur0 = 50_000_000_000_000u128;
    let cur1 = 100_000_000_000_000u128;
    let earlier_idx1_other = 30_000_000_000_000u128;
    let earlier_idx1_fee = 70_000_000_000_000u128; // position 1 (choice 2) on denom index 1 only!
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [
                    { "value": denom0.to_string(), "relay_fee_menu": [{ "value": cur0.to_string() }], "withdraw_fee": "0" },
                    { "value": denom1.to_string(), "relay_fee_menu": [{ "value": cur1.to_string() }], "withdraw_fee": "0" }
                ]
            }]
        }),
    ));

    // Real exit on denom index 1 with earlier_idx1_fee.
    let ctx1 = wallet::exit_context(&w.cfg_id, &[0u8; 20], denom1, &recipient, earlier_idx1_fee);
    let k1 = r40_exit_secret(&w.pub_written, &to_hex(&ctx1), 0);
    let e1 = wallet::exit_commitment(&k1, &recipient, &[0u8; 20], denom1, earlier_idx1_fee, &w.cfg_id);
    let leaf1 = exit_leaf(&w.cfg_id, &[0u8; 20], denom1, &e1);
    // Decoy leaf on denom index 0 with the same fee (never listed for index 0 -> must NOT be found).
    let ctx0 = wallet::exit_context(&w.cfg_id, &[0u8; 20], denom0, &recipient, earlier_idx1_fee);
    let k0 = r40_exit_secret(&w.pub_written, &to_hex(&ctx0), 0);
    let e0 = wallet::exit_commitment(&k0, &recipient, &[0u8; 20], denom0, earlier_idx1_fee, &w.cfg_id);
    let leaf0 = exit_leaf(&w.cfg_id, &[0u8; 20], denom0, &e0);

    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(
            &[0u8; 20],
            &[&[cur0], &[earlier_idx1_other, earlier_idx1_fee]],
            BASE + 5,
        ));
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[cur0], &[cur1]], BASE + 10));
        x.leaves.extend([leaf0, leaf1]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf0, leaf1], BASE + 50));
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res["note"].is_null(), "{res}");

    // Index 0 only tries [0, cur0]; index 1 tries [0, cur1, earlier_idx1_other, earlier_idx1_fee].
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    let idx0_fees: Vec<&str> = combos
        .iter()
        .filter(|c| c["denom"] == denom0.to_string())
        .map(|c| c["max_relay_fee"].as_str().unwrap())
        .collect();
    assert_eq!(idx0_fees, vec!["0", "50000000000000"], "{combos:?}");
    let idx1_fees: Vec<&str> = combos
        .iter()
        .filter(|c| c["denom"] == denom1.to_string())
        .map(|c| c["max_relay_fee"].as_str().unwrap())
        .collect();
    assert_eq!(
        idx1_fees,
        vec!["0", "100000000000000", "30000000000000", "70000000000000"],
        "{combos:?}"
    );

    // Only the index-1 exit is found and rebuilt on index 1.
    assert_eq!(res["added"], 1, "{res}");
    let found = res["found"].as_array().unwrap();
    assert_eq!(found.len(), 1, "{res}");
    assert_eq!(found[0]["exit_commitment"], hex0x(&e1), "{res}");
    assert_eq!(found[0]["denom"], denom1.to_string(), "{res}");
    assert!(found[0]["fee_choice"].is_null(), "{res}");
    assert_eq!(found[0]["fee_from"], "earlier menu", "{res}");

    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(stored["denom_index"], 1, "{stored}");
    assert_eq!(stored["denom"], denom1.to_string(), "{stored}");
    assert_eq!(stored["max_relay_fee"], earlier_idx1_fee.to_string(), "{stored}");
    let expected_words = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 2,
        }
        .digest(),
    );
    assert_eq!(stored["words_text"], expected_words, "{stored}");
    assert!(stored["words_note"].is_null(), "{stored}");
}

// ── Round 45: review fixes for receipt-not-served classification, clock, isolation, texts ──

#[test]
fn r45_receipt_http_200_32602_and_32603_handled_like_null_not_remembered() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let url = "https://r45-200-32602-32603.test/";
    let mut w = world("r45-200-32602-32603", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    let err_32602 = lez::rpc_response_result(
        url,
        "getTransactionReceipt",
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602, "message": "Invalid params"}}),
    )
    .unwrap_err();
    let err_32603 = lez::rpc_response_result(
        url,
        "getTransactionReceipt",
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": "Internal error"}}),
    )
    .unwrap_err();
    assert_eq!(err_32602.rpc_code, Some(-32602));
    assert_eq!(err_32603.rpc_code, Some(-32603));

    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 135;
        n.tx_blocks.insert(tx_hash.clone(), 135);
        let q = n.fail_next.entry("getTransactionReceipt".into()).or_default();
        q.push_back(Some(err_32602.clone()));
        q.push_back(Some(err_32603));
    }

    // Poll 1: HTTP 200 JSON-RPC -32602 -> handled like null (vault check runs, not busy, not remembered).
    w.eth.lock().unwrap().seen.clear();
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "checking", "{s1}");
    assert_ne!(s1["busy"], true, "-32602 must be handled like null, not outage backoff: {s1}");
    assert!(s1.get("note").is_none() || s1["note"].is_null(), "-32602 must not show receipt-unsupported note: {s1}");
    assert!(!w.eth.lock().unwrap().seen.is_empty(), "vault check must run in the same poll");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1
    );
    assert!(
        !lez::receipt_is_known_unsupported(url, clock.now_ms()),
        "-32602 must NOT be remembered as not served"
    );

    // Poll 2: calls getTransactionReceipt again -> gets -32603 -> handled like null, still not remembered.
    w.net.0.lock().unwrap().asked.clear();
    w.eth.lock().unwrap().seen.clear();
    let s2 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s2["stage"], "checking", "{s2}");
    assert_ne!(s2["busy"], true, "-32603 must be handled like null, not outage backoff: {s2}");
    assert!(s2.get("note").is_none() || s2["note"].is_null(), "-32603 must not show receipt-unsupported note: {s2}");
    assert!(!w.eth.lock().unwrap().seen.is_empty(), "vault check must run in the same poll");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "second poll after -32602 must call getTransactionReceipt again"
    );
    assert!(
        !lez::receipt_is_known_unsupported(url, clock.now_ms()),
        "-32603 must NOT be remembered as not served"
    );

    // Poll 3: calls getTransactionReceipt again -> gets success:true -> moves to burned.
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 40 } }));
    }
    let s3 = ok(&w.b.send_back_status(id));
    assert_eq!(s3["stage"], "burned", "{s3}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "third poll after -32603 must call getTransactionReceipt again"
    );

    // Also verify -32602 with an already-recorded vault leaf advances to recorded in the same poll.
    let url2 = "https://r45-200-32602-recorded.test/";
    let mut w2 = world("r45-200-32602-rec", "bridge-test-network-v5");
    w2.net.0.lock().unwrap().url = Some(url2.into());
    let d2 = w2.b.cfg.deployment.clone();
    let cfg2 = util::hex32(&d2.cfg_id).unwrap();
    let plan2 = ok(&w2.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w2.acct), w2.code.clone()));
    let id2 = plan2["id"].as_str().unwrap().to_owned();
    let e2 = util::hex32(plan2["exit_commitment"].as_str().unwrap()).unwrap();
    let leaf2 = exit_leaf(&cfg2, &[0; 20], DENOM, &e2);
    ok(&w2.b.send_back_submit(id2.clone(), "0xabcd".into()));
    {
        let mut x = w2.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf2], &[leaf2], BASE + 10));
        x.leaves = vec![leaf2];
        x.releasable_at = util::now_ms() / 1000 + 3600;
    }
    {
        let mut n = w2.net.0.lock().unwrap();
        n.tip = 136;
        n.tx_blocks.insert("cd".repeat(32), 136);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(err_32602));
    }
    let sr = ok(&w2.b.send_back_status(id2));
    assert_eq!((sr["stage"].as_str(), sr["leaf_index"].as_u64()), (Some("recorded"), Some(0)), "{sr}");
    assert!(!lez::receipt_is_known_unsupported(url2, clock.now_ms()));
}

#[test]
fn r45_receipt_http_400_and_401_non_32601_not_remembered() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let url = "https://r45-400-401.test/";
    let mut w = world("r45-400-401", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 140;
        n.tx_blocks.insert(tx_hash.clone(), 140);
        let q = n.fail_next.entry("getTransactionReceipt".into()).or_default();
        q.push_back(Some(lez::http_status_problem(
            url,
            "getTransactionReceipt",
            400,
            None,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad params"}}"#,
        )));
        q.push_back(Some(lez::http_status_problem(
            url,
            "getTransactionReceipt",
            401,
            None,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"missing credentials"}}"#,
        )));
        q.push_back(Some(lez::http_status_problem(
            url,
            "getTransactionReceipt",
            403,
            None,
            "<html><title>403 Forbidden</title>Cloudflare</html>",
        )));
    }

    for label in ["HTTP 400 non-32601", "HTTP 401 non-32601", "HTTP 403 HTML"] {
        w.net.0.lock().unwrap().asked.clear();
        let st = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(st["stage"], "checking", "{label}: {st}");
        assert_ne!(st["busy"], true, "{label}: {st}");
        assert!(st.get("note").is_none() || st["note"].is_null(), "{label}: must not set receipt-unsupported note: {st}");
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            1,
            "{label}: must call getTransactionReceipt"
        );
        assert!(
            !lez::receipt_is_known_unsupported(url, clock.now_ms()),
            "{label}: must NOT be remembered as not served"
        );
    }

    // Next poll calls getTransactionReceipt again and succeeds.
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 10 } }));
    }
    let sf = ok(&w.b.send_back_status(id));
    assert_eq!(sf["stage"], "burned", "{sf}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1
    );
}

#[test]
fn r45_receipt_http_404_and_405_json_body_remembered_like_403() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    for (status, body) in [
        (404u16, r#"{"error":"not found"}"#),
        (405u16, r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"method not allowed"}}"#),
    ] {
        let url = format!("https://r45-http-{status}-json.test/");
        let mut w = world(&format!("r45-http-{status}"), "bridge-test-network-v5");
        w.net.0.lock().unwrap().url = Some(url.clone());
        let acct = format!("Public/{}", w.acct);
        let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
        let id = plan["id"].as_str().unwrap().to_owned();
        let tx_hash = "cd".repeat(32);

        ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
        {
            let mut n = w.net.0.lock().unwrap();
            n.asked.clear();
            n.tip = 145;
            n.tx_blocks.insert(tx_hash.clone(), 145);
            n.fail_next
                .entry("getTransactionReceipt".into())
                .or_default()
                .push_back(Some(lez::http_status_problem(
                    &url,
                    "getTransactionReceipt",
                    status,
                    None,
                    body,
                )));
        }

        // Poll 1: calls getTransactionReceipt once, remembers refusal for 1 hour, sets plain note.
        let s1 = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(s1["stage"], "checking", "HTTP {status}: {s1}");
        assert_eq!(s1["note"], RECEIPT_UNSUPPORTED_NOTE_NO_GATE, "HTTP {status}: {s1}");
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            1
        );
        assert!(
            lez::receipt_is_known_unsupported(&url, clock.now_ms()),
            "HTTP {status} with JSON body must be remembered"
        );

        // Poll 2 (30 min later, within 1 hour): skips getTransactionReceipt, still runs vault check.
        clock.advance_ms(30 * 60 * 1000);
        w.net.0.lock().unwrap().asked.clear();
        w.eth.lock().unwrap().seen.clear();
        let s2 = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(s2["stage"], "checking", "HTTP {status}: {s2}");
        assert_eq!(s2["reads"]["lez"], 0, "HTTP {status}: remembered endpoint must make 0 LEZ reads: {s2}");
        assert!(
            !w.net.0.lock().unwrap().asked.iter().any(|m| m == "getTransactionReceipt"),
            "HTTP {status}: must skip getTransactionReceipt within the hour"
        );
        assert!(!w.eth.lock().unwrap().seen.is_empty(), "HTTP {status}: vault check must still run");

        // Poll 3 (after 1 hour): calls getTransactionReceipt again.
        clock.advance_ms(30 * 60 * 1000);
        {
            let mut n = w.net.0.lock().unwrap();
            n.asked.clear();
            n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 20 } }));
        }
        let s3 = ok(&w.b.send_back_status(id));
        assert_eq!(s3["stage"], "burned", "HTTP {status}: must re-check after 1 hour: {s3}");
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            1
        );
    }
}

#[test]
fn r45_receipt_http_429_through_patient_client_backs_off_not_remembered() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let url = "https://r45-429-patient.test/";
    let mut w = world("r45-429-patient", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 150;
        n.tx_blocks.insert(tx_hash.clone(), 150);
        // 5 consecutive 429s (Retry-After 10s each) exceed Patient's 20s budget (3 attempts).
        n.throttle.insert("getTransactionReceipt".into(), 5);
    }

    // Poll 1: Patient retries 429s up to its 20s budget, then returns rate_limited -> backs off, not remembered.
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "checking", "{s1}");
    assert_eq!(s1["busy"], true, "HTTP 429 past Patient budget must set busy=true: {s1}");
    assert_eq!(s1["note"], lez::BUSY_TEXT, "{s1}");
    let rcpt_calls = w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count();
    assert!(
        rcpt_calls >= 2,
        "Patient client must retry HTTP 429 before giving up (saw {rcpt_calls} call(s))"
    );
    assert!(
        !stand_in::slept().is_empty(),
        "Patient client must sleep between 429 retries"
    );
    assert!(
        !lez::receipt_is_known_unsupported(url, clock.now_ms()),
        "HTTP 429 must never be remembered as not served"
    );

    // Poll 2 immediately (within backoff window): backed off, makes 0 RPC calls.
    w.net.0.lock().unwrap().asked.clear();
    let s2 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s2["stage"], "checking", "{s2}");
    assert_eq!(s2["busy"], true, "immediate poll during backoff must stay busy: {s2}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        0,
        "backed-off poll must not call getTransactionReceipt"
    );

    // Advance past backoff and clear throttle -> Poll 3 calls getTransactionReceipt again and advances to burned.
    clock.advance_s(15);
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.throttle.remove("getTransactionReceipt");
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 30 } }));
    }
    let s3 = ok(&w.b.send_back_status(id));
    assert_eq!(s3["stage"], "burned", "{s3}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "poll after 429 backoff must call getTransactionReceipt again"
    );
}

#[test]
fn r45_recover_exits_memo_skips_remembered_endpoint() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let url = "https://r45-recover-memo.test/";
    let mut w = recover_world("r45-recover-memo", true);
    w.net.0.lock().unwrap().url = Some(url.into());
    let d = w.b.cfg.deployment.clone();
    let recipient = [0x58u8; 20];
    let recipient_hex = util::checksum_address(&recipient);

    let (_, e0, nf0, leaf0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    let (_, e1, nf1, leaf1) = r40_derive(&w, &w.pub_written, &recipient, 0, 1);
    let blk0 = w.genesis + 4;
    let blk1 = w.genesis + 6;
    let tx0 = "33".repeat(32);
    let tx1 = "44".repeat(32);

    {
        let mut n = w.net.0.lock().unwrap();
        n.blocks.insert(blk0, r40_lez_block(&w.config_pda, &e0));
        n.blocks.insert(blk1, r40_lez_block(&w.config_pda, &e1));
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not served here"}}"#,
            )));
    }
    let make_sb = |id: &str, e: [u8; 32], nf: [u8; 32], leaf: [u8; 32], ki: u64, burn_tx: &str, blk: u64| {
        json!({
            "id": id,
            "created": util::now_ms(),
            "deployment": d.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": d.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 0,
            "max_relay_fee": "0",
            "withdraw_fee": "0",
            "key_index": ki,
            "index_key": format!("sendback/{}/{}/{}/{}/0", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient)),
            "exit_commitment": hex0x(&e),
            "release_nullifier": hex0x(&nf),
            "exit_leaf": hex0x(&leaf),
            "words_text": "test",
            "burn_tx": burn_tx,
            "burn_block": blk,
            "scanned_to": blk,
            "stage": "reverted",
        })
    };
    {
        let mut all = w.b.store().load().unwrap();
        all["send_backs"] = json!([
            make_sb("sb-r45-memo-0", e0, nf0, leaf0, 0, &tx0, blk0),
            make_sb("sb-r45-memo-1", e1, nf1, leaf1, 1, &tx1, blk1),
        ]);
        w.b.store().save(&all).unwrap();
    }

    // First recover_exits: first check_burn_tx_applied gets 403 -32601 and remembers url;
    // second send-back in the same call skips getTransactionReceipt (1 call total, not 2).
    w.net.0.lock().unwrap().asked.clear();
    let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r1["repaired"].as_array().unwrap().len(), 0, "{r1}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "second check_burn_tx_applied in the same recover_exits must reuse memo"
    );
    assert!(lez::receipt_is_known_unsupported(url, clock.now_ms()));

    // Second recover_exits 30 minutes later: endpoint is still remembered -> 0 getTransactionReceipt calls.
    clock.advance_ms(30 * 60 * 1000);
    w.net.0.lock().unwrap().asked.clear();
    let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r2["repaired"].as_array().unwrap().len(), 0, "{r2}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        0,
        "remembered endpoint must not be asked again by recover_exits within 1 hour"
    );

    // After 1 hour passes: recover_exits asks getTransactionReceipt again and repairs when receipt says applied.
    clock.advance_ms(30 * 60 * 1000);
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tx_receipts.insert(tx0, json!({ "success": true, "fee": { "gas_exec": 50 } }));
        n.tx_receipts.insert(tx1, json!({ "success": false, "fee": { "gas_exec": 50 } }));
    }
    let r3 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r3["repaired"].as_array().unwrap().len(), 1, "{r3}");
    assert_eq!(r3["repaired"][0]["id"], "sb-r45-memo-0");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        2,
        "after 1 hour, recover_exits must query getTransactionReceipt again"
    );
}

#[test]
fn r45_receipt_memo_expires_when_clock_goes_back() {
    let t0 = 1_700_000_000_000u64;
    let clock = crate::retry::clock::FakeClock::new(t0);
    let url = "https://r45-clock-back-sb.test/";
    let mut w = world("r45-clock-back-sb", "bridge-test-network-v5");
    w.net.0.lock().unwrap().url = Some(url.into());
    let acct = format!("Public/{}", w.acct);
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
    let id = plan["id"].as_str().unwrap().to_owned();
    let tx_hash = "cd".repeat(32);

    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tip = 160;
        n.tx_blocks.insert(tx_hash.clone(), 160);
        n.fail_next
            .entry("getTransactionReceipt".into())
            .or_default()
            .push_back(Some(lez::http_status_problem(
                url,
                "getTransactionReceipt",
                403,
                None,
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not served here"}}"#,
            )));
    }

    // Poll 1 at t0 remembers endpoint.
    let s1 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s1["stage"], "checking", "{s1}");
    assert!(lez::receipt_is_known_unsupported(url, t0));

    // Poll 2 at t0 + 1000 skips getTransactionReceipt.
    clock.advance_ms(1_000);
    w.net.0.lock().unwrap().asked.clear();
    let s2 = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(s2["stage"], "checking", "{s2}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        0
    );

    // Wall clock moves backwards past t0: entry counts as expired and Poll 3 asks again.
    clock.set_ms(t0 - 1);
    assert!(
        !lez::receipt_is_known_unsupported(url, clock.now_ms()),
        "entry must count as expired when clock moves backwards past its timestamp"
    );
    {
        let mut n = w.net.0.lock().unwrap();
        n.asked.clear();
        n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 25 } }));
    }
    let s3 = ok(&w.b.send_back_status(id));
    assert_eq!(s3["stage"], "burned", "{s3}");
    assert_eq!(
        w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
        1,
        "backward clock jump must expire memo and re-query getTransactionReceipt"
    );
}

#[test]
fn r45_no_burn_tx_checking_record_gets_plain_note_and_no_receipt_wording() {
    // Case A: record rebuilt by recover_exits (no burn_tx) on a bridge WITHOUT a committee gate,
    // even while the LEZ endpoint DOES serve receipts.
    let mut w = recover_world("r45-no-tx-note", true);
    w.eth.lock().unwrap().checkpoint_tip_id = None;
    let recipient = [0x59u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let (_, e, _, leaf) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    let burn_blk = w.genesis + 5;
    w.net.0.lock().unwrap().blocks.insert(burn_blk, r40_lez_block(&w.config_pda, &e));

    let rec = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(rec["added"], 1, "{rec}");
    let id = rec["found"][0]["id"].as_str().unwrap().to_owned();
    // Limit #3 accurately states that burns without a transaction hash stay in checking on any bridge without a committee gate.
    let limit2 = rec["limits"][2].as_str().unwrap_or("");
    assert!(
        limit2.contains("without a transaction hash") && limit2.contains("even where the network serves receipts"),
        "limit text must explain no-burn_tx records on bridges without a gate: {limit2}"
    );

    // Before first poll, send_backs() text must NOT say "waiting for the receipt".
    let list_before = ok(&w.b.send_backs());
    let text_before = list_before["send_backs"][0]["text"].as_str().unwrap_or("");
    assert!(
        !text_before.to_ascii_lowercase().contains("receipt"),
        "no-burn_tx record must not say waiting for the receipt: {text_before}"
    );

    // Poll: no getTransactionReceipt call, gets NO_BURN_TX_NOTE_NO_GATE, text & wait omit "receipt".
    w.net.0.lock().unwrap().asked.clear();
    let st = ok(&w.b.send_back_status(id.clone()));
    assert_eq!(st["stage"], "checking", "{st}");
    assert_ne!(st["busy"], true, "{st}");
    assert_eq!(st["note"], NO_BURN_TX_NOTE_NO_GATE, "{st}");
    assert!(
        !st["text"].as_str().unwrap_or("").to_ascii_lowercase().contains("receipt"),
        "no-burn_tx checking text must not mention receipt: {st}"
    );
    assert!(
        !st["wait"]["what"].as_str().unwrap_or("").to_ascii_lowercase().contains("receipt"),
        "no-burn_tx checking wait must not mention receipt: {st}"
    );
    assert!(
        !w.net.0.lock().unwrap().asked.iter().any(|m| m == "getTransactionReceipt"),
        "no-burn_tx record must never call getTransactionReceipt"
    );
    let list_after = ok(&w.b.send_backs());
    assert_eq!(list_after["send_backs"][0]["note"], NO_BURN_TX_NOTE_NO_GATE, "{list_after}");

    // Once Ethereum records the leaf, it transitions to recorded and clears the note.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(update_log(0, &[leaf], &[leaf], BASE + 15));
        x.leaves = vec![leaf];
    }
    let st_rec = ok(&w.b.send_back_status(id));
    assert_eq!(st_rec["stage"], "recorded", "{st_rec}");
    assert!(st_rec.get("note").is_none() || st_rec["note"].is_null(), "{st_rec}");

    // Case B: record found by scanning after an ambiguous post (no burn_tx) on a bridge WITH a committee gate
    // gets NO_BURN_TX_NOTE_GATE (without the no-gate clause) and clears on reverted.
    let mut wg = world("r45-no-tx-gate", "bridge-test-network-v5");
    wg.eth.lock().unwrap().checkpoint_tip_id = Some(100);
    let plan_g = ok(&wg.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", wg.acct), wg.code.clone()));
    let id_g = plan_g["id"].as_str().unwrap().to_owned();
    let e_g = util::hex32(plan_g["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut n = wg.net.0.lock().unwrap();
        n.tip = 115;
        n.blocks.insert(112, e_g.to_vec());
    }
    let sg1 = ok(&wg.b.send_back_status(id_g.clone()));
    assert_eq!(sg1["stage"], "checking", "{sg1}");
    assert_eq!(sg1["note"], NO_BURN_TX_NOTE_GATE, "{sg1}");
    assert!(
        !sg1["note"].as_str().unwrap_or("").to_ascii_lowercase().contains("stays at this step"),
        "gated bridge note must not include no-gate clause: {sg1}"
    );
    assert!(!sg1["text"].as_str().unwrap_or("").to_ascii_lowercase().contains("receipt"), "{sg1}");

    wg.eth.lock().unwrap().checkpoint_tip_id = Some(115);
    let sg2 = ok(&wg.b.send_back_status(id_g));
    assert_eq!(sg2["stage"], "reverted", "{sg2}");
    assert!(sg2.get("note").is_none() || sg2["note"].is_null(), "{sg2}");
}

// ── Round 46: review fixes for round 44 (compare words, unread menus, hardening, 16-cap) ──

#[test]
fn r46_recover_exits_no_guessed_words_when_history_unreadable_or_moved_or_disagrees() {
    let recipient = [0x71u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;

    // Case 1: event 1 [[a, b]], event 2 [[b]] (current = [b]). User sent back with choice 2 (fee b)
    // and also made a fee-0 (self-relay) exit. eth_getLogs fails -> b must get words_text: null
    // with the unread-history note (never choice 1's words), while fee 0 stays choice 0's words.
    {
        let mut w = recover_world("r46-words-unreadable", true);
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        let (_, e_0, _, leaf_0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.fail_logs_topic.insert(
                crate::vault::relay_fee_menu_set_topic(),
                "eth_getLogs failed".to_owned(),
            );
            x.leaves.extend([leaf_b, leaf_0]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b, leaf_0], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 2, "{res}");
        let sbs = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_b = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_b)).unwrap();
        let rec_0 = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_0)).unwrap();

        assert!(rec_b["words_text"].is_null(), "unreadable history must not guess choice 1 words: {rec_b}");
        assert!(
            rec_b["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("the relay-fee menu history could not be read in full"),
            "{rec_b}"
        );
        let st_b = ok(&w.b.send_back_status(rec_b["id"].as_str().unwrap().to_owned()));
        assert!(st_b["words_text"].is_null(), "{st_b}");
        assert_eq!(st_b["words_note"], rec_b["words_note"], "{st_b}");

        let expected_0 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 0,
            }
            .digest(),
        );
        assert_eq!(rec_0["words_text"], expected_0, "fee 0 must keep choice 0 words even when history fails: {rec_0}");
        assert!(rec_0["words_note"].is_null(), "{rec_0}");
    }

    // Case 2: event 1 [[a, b]], event 2 [[b]] (current = [b]) WITH history readable ->
    // current value b moved from pos 1 to pos 0 -> words_text: null with "more than one menu position".
    {
        let mut w = recover_world("r46-words-current-moved", true);
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_b]], BASE + 10));
            x.leaves.push(leaf_b);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert!(res["note"].is_null(), "{res}");
        assert_eq!(res["added"], 1, "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored["exit_commitment"], hex0x(&e_b));
        assert!(stored["words_text"].is_null(), "current value that moved position must have null words_text: {stored}");
        assert!(
            stored["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("this fee sat at more than one menu position"),
            "{stored}"
        );
        let st = ok(&w.b.send_back_status(stored["id"].as_str().unwrap().to_owned()));
        assert!(st["words_text"].is_null(), "{st}");
        assert_eq!(st["words_note"], stored["words_note"], "{st}");
    }

    // Case 3: current menu [a, b] with history readable ([[a, b]]) -> b stayed at position 1 == current mi 1 ->
    // rebuilds choice 2's words and words_note: null.
    {
        let mut w = recover_world("r46-words-readable-choice2", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [
                            { "value": fee_a.to_string() },
                            { "value": fee_b.to_string() }
                        ],
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.push(leaf_b);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert!(res["note"].is_null(), "{res}");
        assert_eq!(res["added"], 1, "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored["exit_commitment"], hex0x(&e_b));
        let expected_2 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 2,
            }
            .digest(),
        );
        assert_eq!(stored["words_text"], expected_2, "{stored}");
        assert!(stored["words_note"].is_null(), "{stored}");
        let st = ok(&w.b.send_back_status(stored["id"].as_str().unwrap().to_owned()));
        assert_eq!(st["words_text"], expected_2, "{st}");
        assert!(st["words_note"].is_null(), "{st}");
    }

    // Case 4a: history has [[a, b]] only while vault's current menu is [b] -> history and current menu disagree.
    {
        let mut w = recover_world("r46-words-disagree", true);
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.push(leaf_b);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 1, "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored["exit_commitment"], hex0x(&e_b));
        assert!(stored["words_text"].is_null(), "disagreeing history/current menu must give null words: {stored}");
        assert!(
            stored["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("the history and the vault's current menu disagree"),
            "{stored}"
        );
    }

    // Case 4b: token has NO RelayFeeMenuSet events at all while vault's current menu is [b] ->
    // words_text: null with the unread-history note.
    {
        let mut w = recover_world("r46-words-no-events", true);
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.leaves.push(leaf_b);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 1, "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored["exit_commitment"], hex0x(&e_b));
        assert!(stored["words_text"].is_null(), "missing token events must give null words: {stored}");
        assert!(
            stored["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("the relay-fee menu history could not be read in full"),
            "{stored}"
        );
    }
}

#[test]
fn r46_vault_denom_unlisted_on_lez_with_menu_set_gives_no_incomplete_note() {
    let mut w = recover_world("r46-unread-denom-menu", true);
    let recipient = [0x72u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let denom0 = DENOM;
    let denom1 = DENOM * 10;
    let cur0 = 50_000_000_000_000u128;
    let cur1_unlisted = 200_000_000_000_000u128;
    let eth_addr = eth::addr_hex(&[0u8; 20]);

    // LEZ lists only denom0 (1 denom), while the vault has [denom0, denom1] and vault::read
    // therefore read relay_fee_menu only for index 0 (length 1).
    let lez_json = json!({
        "tokens": [{
            "eth_token": eth_addr,
            "registered": true,
            "denoms": [denom0.to_string()],
            "claims": [0],
            "burns": [0],
        }]
    });
    let vault_json = json!({
        "exits_possible": true,
        "tokens": [{
            "eth_token": eth_addr,
            "registered": true,
            "denoms": [denom0.to_string(), denom1.to_string()],
            "deposit_fees": ["0", "0"],
            "withdraw_fees": ["0", "0"],
            "relay_fee_menu": [[cur0.to_string()]],
            "counters": [{ "deposits": 0 }],
            "cap": {},
        }]
    });
    let shaped = crate::shape_registry(
        &w.b.cfg.deployment,
        Some(&lez_json),
        Some(&vault_json),
        None,
        None,
        None,
        false,
        None,
        &[],
        false,
        "test-eth",
        "test-lez",
    );
    let shaped_denoms = shaped["tokens"][0]["denoms"].as_array().unwrap();
    assert_eq!(shaped_denoms.len(), 2, "{shaped}");
    assert_eq!(shaped_denoms[0]["relay_fee_menu_read"], true, "{shaped}");
    assert_eq!(shaped_denoms[1]["relay_fee_menu_read"], false, "{shaped}");
    assert_eq!(shaped_denoms[1]["relay_fee_menu"].as_array().unwrap().len(), 0, "{shaped}");

    // Latest RelayFeeMenuSet has menus for BOTH denom0 and the LEZ-unlisted denom1 -> no false note!
    w.b.registry_cache = Some((util::now_ms(), shaped.clone()));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[cur0], &[cur1_unlisted]], BASE + 10));
    }
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(
        res["note"].is_null(),
        "vault denom unlisted on Logos (menu not read) must not trigger incomplete-history note: {res}"
    );
    assert!(res["notes"].as_array().unwrap().is_empty(), "{res}");

    // A genuine mismatch on the read denom0 MUST still trigger the incomplete-history note.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[25_000_000_000_000], &[cur1_unlisted]], BASE + 10));
    }
    let res_bad = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(
        res_bad["note"].as_str().unwrap_or("").contains("log history looks incomplete"),
        "real mismatch on read denom0 must still emit incomplete-history note: {res_bad}"
    );

    // When LEZ lists 0 denoms for a token (so no denom's menu was read), no false note either.
    let lez_zero = json!({
        "tokens": [{
            "eth_token": eth_addr,
            "registered": true,
            "denoms": [],
            "claims": [],
            "burns": [],
        }]
    });
    let vault_zero_menus = json!({
        "exits_possible": true,
        "tokens": [{
            "eth_token": eth_addr,
            "registered": true,
            "denoms": [denom0.to_string()],
            "deposit_fees": ["0"],
            "withdraw_fees": ["0"],
            "relay_fee_menu": [],
            "counters": [],
            "cap": {},
        }]
    });
    let shaped_zero = crate::shape_registry(
        &w.b.cfg.deployment,
        Some(&lez_zero),
        Some(&vault_zero_menus),
        None,
        None,
        None,
        false,
        None,
        &[],
        false,
        "test-eth",
        "test-lez",
    );
    assert_eq!(shaped_zero["tokens"][0]["denoms"][0]["relay_fee_menu_read"], false, "{shaped_zero}");
    w.b.registry_cache = Some((util::now_ms(), shaped_zero));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[cur0]], BASE + 10));
    }
    let res_zero = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res_zero["note"].is_null(), "{res_zero}");
}

#[test]
fn r46_prefetched_first_batch_used_only_when_ctx_matches_first_ctx() {
    let ctx_a = vec![0x11u8; 32];
    let ctx_b = vec![0x22u8; 32];
    let sentinel = vec![[0xabu8; 32]; 2];
    let mut prefetched = Some(sentinel.clone());

    // A spec whose ctx is NOT first_ctx must NOT consume the prefetched batch.
    assert!(crate::names_mode::take_prefetched_first_batch(&mut prefetched, Some(&ctx_a), &ctx_b, 0).is_none());
    assert!(prefetched.is_some(), "mismatched ctx must leave prefetched batch untouched");

    // A later round (next_first != 0) must NOT consume the prefetched batch even if ctx matches.
    assert!(crate::names_mode::take_prefetched_first_batch(&mut prefetched, Some(&ctx_a), &ctx_a, 64).is_none());
    assert!(prefetched.is_some(), "next_first != 0 must leave prefetched batch untouched");

    // Missing first_ctx must NOT consume the prefetched batch.
    assert!(crate::names_mode::take_prefetched_first_batch(&mut prefetched, None, &ctx_a, 0).is_none());
    assert!(prefetched.is_some(), "None first_ctx must leave prefetched batch untouched");

    // Exact match (ctx == first_ctx && next_first == 0) consumes the batch exactly once.
    let got = crate::names_mode::take_prefetched_first_batch(&mut prefetched, Some(&ctx_a), &ctx_a, 0);
    assert_eq!(got, Some(sentinel));
    assert!(prefetched.is_none());
    assert!(crate::names_mode::take_prefetched_first_batch(&mut prefetched, Some(&ctx_a), &ctx_a, 0).is_none());

    // End-to-end check: recover_exits with gap_limit=70 (two 64-batches per spec) and 2 specs
    // (fee 0 + current fee) makes exactly 4 app_secret calls — reusing the prefetched batch only
    // for first_ctx at first=0 and calling app_secret with each distinct ctx for every other spec/round.
    let mut w = recover_world("r46-prefetch-ctx", true);
    let recipient = [0x73u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let _ = stand_in::asked();
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "70".into()));
    assert_eq!(res["wallet_calls"], 4, "{res}");
    let secret_calls: Vec<(String, u64)> = stand_in::asked()
        .into_iter()
        .filter(|(m, _)| m == "app_secret")
        .map(|(_, args)| (args[2].as_str().unwrap().to_owned(), args[4].as_u64().unwrap()))
        .collect();
    assert_eq!(secret_calls.len(), 4, "expected 1 call per (ctx, first): {secret_calls:?}");
    let ctx0_hex = to_hex(&wallet::exit_context(&w.cfg_id, &[0u8; 20], DENOM, &recipient, 0));
    let ctx1_hex = to_hex(&wallet::exit_context(&w.cfg_id, &[0u8; 20], DENOM, &recipient, 50_000_000_000_000));
    assert_eq!(
        secret_calls.iter().filter(|(c, f)| c == &ctx0_hex && *f == 0).count(),
        1,
        "first_ctx at first=0 must be requested once (prefetched and reused): {secret_calls:?}"
    );
    assert_eq!(
        secret_calls.iter().filter(|(c, f)| c == &ctx1_hex && *f == 0).count(),
        1,
        "non-first ctx at first=0 must make its own app_secret call: {secret_calls:?}"
    );
    assert_eq!(
        secret_calls.iter().filter(|(c, f)| c == &ctx0_hex && *f == 64).count(),
        1,
        "first_ctx at first=64 must make its own app_secret call: {secret_calls:?}"
    );
    assert_eq!(
        secret_calls.iter().filter(|(c, f)| c == &ctx1_hex && *f == 64).count(),
        1,
        "non-first ctx at first=64 must make its own app_secret call: {secret_calls:?}"
    );
}

#[test]
fn r46_recover_exits_16_cap_sorts_out_of_order_logs_and_resets_per_denom() {
    let mut w = recover_world("r46-cap-16-ooo-2denoms", true);
    let recipient = [0x74u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let denom0 = DENOM;
    let denom1 = DENOM * 10;
    let cur0 = 500_000u128;
    let cur1 = 900_000u128;
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [
                    { "value": denom0.to_string(), "relay_fee_menu": [{ "value": cur0.to_string() }], "withdraw_fee": "0" },
                    { "value": denom1.to_string(), "relay_fee_menu": [{ "value": cur1.to_string() }], "withdraw_fee": "0" }
                ]
            }]
        }),
    ));

    let derive_denom = |denom: u128, fee: u128| -> ([u8; 32], [u8; 32]) {
        let ctx = wallet::exit_context(&w.cfg_id, &[0u8; 20], denom, &recipient, fee);
        let k = r40_exit_secret(&w.pub_written, &to_hex(&ctx), 0);
        let e = wallet::exit_commitment(&k, &recipient, &[0u8; 20], denom, fee, &w.cfg_id);
        let leaf = exit_leaf(&w.cfg_id, &[0u8; 20], denom, &e);
        (e, leaf)
    };
    let (e_d0_in, leaf_d0_in) = derive_denom(denom0, 5_000);
    let (_e_d0_out, leaf_d0_out) = derive_denom(denom0, 1_000);
    let (e_d1_in, leaf_d1_in) = derive_denom(denom1, 103_000);
    let (_e_d1_out, leaf_d1_out) = derive_denom(denom1, 101_000);

    // 6 events in chronological order by (block, log_index):
    //   ev1: (BASE+5,  idx 0) -> denom0 [1k..4k] (skipped), denom1 [101k, 102k] (skipped)
    //   ev2: (BASE+5,  idx 2) -> denom0 [5k..8k] (kept),    denom1 [103k..106k] (kept)
    //   ev3: (BASE+8,  idx 1) -> denom0 [9k..12k],          denom1 [107k..110k]
    //   ev4: (BASE+8,  idx 3) -> denom0 [13k..16k],         denom1 [111k..114k]
    //   ev5: (BASE+12, idx 0) -> denom0 [17k..20k],         denom1 [115k..118k]
    //   ev6: (BASE+15, idx 0) -> denom0 [cur0],             denom1 [cur1] (latest = current)
    let ev1 = relay_fee_menu_log_at(&[0u8; 20], &[&[1_000, 2_000, 3_000, 4_000], &[101_000, 102_000]], BASE + 5, 0);
    let ev2 = relay_fee_menu_log_at(&[0u8; 20], &[&[5_000, 6_000, 7_000, 8_000], &[103_000, 104_000, 105_000, 106_000]], BASE + 5, 2);
    let ev3 = relay_fee_menu_log_at(&[0u8; 20], &[&[9_000, 10_000, 11_000, 12_000], &[107_000, 108_000, 109_000, 110_000]], BASE + 8, 1);
    let ev4 = relay_fee_menu_log_at(&[0u8; 20], &[&[13_000, 14_000, 15_000, 16_000], &[111_000, 112_000, 113_000, 114_000]], BASE + 8, 3);
    let ev5 = relay_fee_menu_log_at(&[0u8; 20], &[&[17_000, 18_000, 19_000, 20_000], &[115_000, 116_000, 117_000, 118_000]], BASE + 12, 0);
    let ev6 = relay_fee_menu_log_at(&[0u8; 20], &[&[cur0], &[cur1]], BASE + 15, 0);

    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        // Deliberately push logs out of order (both by block and by logIndex within the same block).
        x.logs.extend([ev6, ev4, ev2, ev5, ev1, ev3]);
        x.leaves.extend([leaf_d0_in, leaf_d0_out, leaf_d1_in, leaf_d1_out]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_d0_in, leaf_d0_out, leaf_d1_in, leaf_d1_out], BASE + 50));
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    let combos = res["scanned"]["combinations"].as_array().unwrap();
    // Per denom: 1 (fee 0) + 1 (current) + 16 (newest earlier) = 18; across 2 denoms = 36.
    assert_eq!(combos.len(), 36, "expected 18 combinations per denom across 2 denoms: {combos:?}");

    let earlier_for = |denom: u128| -> Vec<u128> {
        let ds = denom.to_string();
        combos
            .iter()
            .filter(|c| c["denom"] == ds && c["fee_from"] == "earlier menu")
            .map(|c| c["max_relay_fee"].as_str().unwrap().parse::<u128>().unwrap())
            .collect()
    };
    let d0_earlier = earlier_for(denom0);
    let d1_earlier = earlier_for(denom1);
    assert_eq!(d0_earlier.len(), 16, "denom0 must get its full 16 newest earlier fees: {d0_earlier:?}");
    assert_eq!(d1_earlier.len(), 16, "denom1 must reset the 16-cap and get its own 16 newest: {d1_earlier:?}");
    for expected in (5u128..=20).map(|i| i * 1_000) {
        assert!(d0_earlier.contains(&expected), "denom0 missing newest fee {expected}: {d0_earlier:?}");
    }
    for skipped in (1u128..=4).map(|i| i * 1_000) {
        assert!(!d0_earlier.contains(&skipped), "denom0 must skip oldest fee {skipped}: {d0_earlier:?}");
    }
    for expected in (103u128..=118).map(|i| i * 1_000) {
        assert!(d1_earlier.contains(&expected), "denom1 missing newest fee {expected}: {d1_earlier:?}");
    }
    for skipped in [101_000u128, 102_000] {
        assert!(!d1_earlier.contains(&skipped), "denom1 must skip oldest fee {skipped}: {d1_earlier:?}");
    }

    // Both 16th-newest exits (from ev2, same block as ev1 but higher logIndex) are found;
    // both oldest exits (from ev1) are skipped.
    assert_eq!(res["added"], 2, "{res}");
    let found_es: Vec<&str> = res["found"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["exit_commitment"].as_str())
        .collect();
    assert!(found_es.contains(&hex0x(&e_d0_in).as_str()), "{res}");
    assert!(found_es.contains(&hex0x(&e_d1_in).as_str()), "{res}");

    // Only the 16-cap note (4 + 2 = 6 skipped); no false "incomplete" note because ev6 sorted last.
    let notes = res["notes"].as_array().unwrap();
    assert_eq!(notes.len(), 1, "expected only the 16-cap skip note (ev6 must sort as latest): {notes:?}");
    let note = notes[0].as_str().unwrap_or("");
    assert!(
        note.contains("16") && note.contains("6 older values were skipped"),
        "expected 6 skipped across both denoms: {note}"
    );
}

#[test]
fn r47_receipt_transient_32601_backs_off_not_remembered_while_501_403_200_32601_are() {
    let clock = crate::retry::clock::FakeClock::new(1_700_000_000_000);
    let body_32601 =
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#;

    // Part A: HTTP 503 and HTTP 502 with JSON body carrying -32601 must back off as transient,
    // never be remembered, never set the "network doesn't report" note, and call
    // getTransactionReceipt again on the next poll after backoff.
    for status in [503u16, 502] {
        let url = format!("https://r47-transient-{status}-32601.test/");
        let mut w = world(&format!("r47-tr-{status}"), "bridge-test-network-v5");
        w.net.0.lock().unwrap().url = Some(url.clone());
        let acct = format!("Public/{}", w.acct);
        let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
        let id = plan["id"].as_str().unwrap().to_owned();
        let tx_hash = "cd".repeat(32);

        ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
        let prob = lez::http_status_problem(&url, "getTransactionReceipt", status, None, body_32601);
        assert!(prob.is_transient(), "HTTP {status} must be transient");
        assert_eq!(prob.rpc_code, Some(lez::JSONRPC_METHOD_NOT_FOUND));
        {
            let mut n = w.net.0.lock().unwrap();
            n.asked.clear();
            n.tip = 170;
            n.tx_blocks.insert(tx_hash.clone(), 170);
            n.fail_next
                .entry("getTransactionReceipt".into())
                .or_default()
                .push_back(Some(prob));
        }

        // Poll 1: backs off as transient, not remembered, no "network doesn't report" note.
        let s1 = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(s1["stage"], "checking", "HTTP {status} -32601: {s1}");
        assert_eq!(s1["busy"], true, "HTTP {status} -32601 must back off as transient: {s1}");
        let note1 = s1["note"].as_str().unwrap_or("");
        assert!(
            !note1.contains("doesn't report"),
            "HTTP {status} -32601 must not set the 'network doesn't report' note: {note1}"
        );
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            1
        );
        assert!(
            !lez::receipt_is_known_unsupported(&url, clock.now_ms()),
            "HTTP {status} -32601 must NOT be remembered as not served"
        );

        // Immediate Poll 2 (within backoff window): stays backed off, makes 0 receipt calls.
        w.net.0.lock().unwrap().asked.clear();
        let s2 = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(s2["stage"], "checking", "HTTP {status} -32601 backoff poll: {s2}");
        assert_eq!(s2["busy"], true, "HTTP {status} -32601 immediate poll must stay backed off: {s2}");
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            0,
            "HTTP {status} -32601 backed-off poll must not call getTransactionReceipt"
        );

        // Advance past backoff window -> Poll 3 calls getTransactionReceipt again and advances to burned.
        clock.advance_s(15);
        {
            let mut n = w.net.0.lock().unwrap();
            n.asked.clear();
            n.tx_receipts.insert(tx_hash, json!({ "success": true, "fee": { "gas_exec": 25 } }));
        }
        let s3 = ok(&w.b.send_back_status(id));
        assert_eq!(s3["stage"], "burned", "HTTP {status} -32601 poll after backoff: {s3}");
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            1,
            "HTTP {status} -32601 poll after backoff must call getTransactionReceipt again"
        );
    }

    // Part B (regression guards): HTTP 501 with -32601, HTTP 403 JSON -32601, and HTTP 200 with
    // -32601 are still remembered as "not served" and skip getTransactionReceipt on the next poll.
    let cases: [(&str, lez::Problem); 3] = [
        (
            "501",
            lez::http_status_problem(
                "https://r47-guard-501.test/",
                "getTransactionReceipt",
                501,
                None,
                body_32601,
            ),
        ),
        (
            "403",
            lez::http_status_problem(
                "https://r47-guard-403.test/",
                "getTransactionReceipt",
                403,
                None,
                body_32601,
            ),
        ),
        (
            "200",
            lez::rpc_response_result(
                "https://r47-guard-200.test/",
                "getTransactionReceipt",
                json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}}),
            )
            .unwrap_err(),
        ),
    ];
    for (label, prob) in cases {
        let url = format!("https://r47-guard-{label}.test/");
        let mut w = world(&format!("r47-guard-{label}"), "bridge-test-network-v5");
        w.net.0.lock().unwrap().url = Some(url.clone());
        let acct = format!("Public/{}", w.acct);
        let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct, w.code.clone()));
        let id = plan["id"].as_str().unwrap().to_owned();
        let tx_hash = "cd".repeat(32);

        ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
        {
            let mut n = w.net.0.lock().unwrap();
            n.asked.clear();
            n.tip = 175;
            n.tx_blocks.insert(tx_hash, 175);
            n.fail_next
                .entry("getTransactionReceipt".into())
                .or_default()
                .push_back(Some(prob));
        }

        // Poll 1: remembered as not served, sets RECEIPT_UNSUPPORTED_NOTE_NO_GATE.
        let s1 = ok(&w.b.send_back_status(id.clone()));
        assert_eq!(s1["stage"], "checking", "HTTP {label} -32601: {s1}");
        assert_ne!(s1["busy"], true, "HTTP {label} -32601 must not back off: {s1}");
        assert_eq!(s1["note"], RECEIPT_UNSUPPORTED_NOTE_NO_GATE, "HTTP {label} -32601: {s1}");
        assert!(
            lez::receipt_is_known_unsupported(&url, clock.now_ms()),
            "HTTP {label} -32601 must be remembered as not served"
        );
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            1
        );

        // Poll 2 (within 1 hour): skips getTransactionReceipt.
        clock.advance_ms(60_000);
        w.net.0.lock().unwrap().asked.clear();
        let s2 = ok(&w.b.send_back_status(id));
        assert_eq!(s2["stage"], "checking", "HTTP {label} -32601 poll 2: {s2}");
        assert_eq!(
            w.net.0.lock().unwrap().asked.iter().filter(|m| *m == "getTransactionReceipt").count(),
            0,
            "HTTP {label} -32601 must skip getTransactionReceipt while remembered"
        );
    }
}

#[test]
fn r47_exit_recovery_limits_matches_fixture_and_has_non_contradictory_sentence() {
    let mut w = recover_world("r47-limits-parity", true);
    let recipient_hex = util::checksum_address(&[0x5au8; 20]);
    let rec = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));

    let fx_path = format!("{}/../../fixtures/v2-demo/recover_exits.json", env!("CARGO_MANIFEST_DIR"));
    let fx: Value = serde_json::from_str(&std::fs::read_to_string(&fx_path).unwrap()).unwrap();
    let fx_limits = &fx["value"]["limits"];

    assert_eq!(
        &rec["limits"], fx_limits,
        "user-facing recover_exits limits must equal recover_exits.json fixture limits"
    );
    assert_eq!(
        &names_mode::exit_recovery_limits(), fx_limits,
        "exit_recovery_limits() must equal recover_exits.json fixture limits"
    );

    let limit2 = rec["limits"][2].as_str().unwrap_or("");
    let new_clause =
        "(on a bridge without a committee gate, such a burn that didn't apply stays in checking, even where the network serves receipts)";
    let old_clause =
        "without a transaction hash — or on a network without receipts — that didn't apply stays in checking, even where the network serves receipts";
    assert!(
        limit2.contains(new_clause),
        "limits[2] must contain the new sentence: {limit2}"
    );
    assert!(
        !limit2.contains(old_clause) && !limit2.contains("or on a network without receipts"),
        "limits[2] must not contain the old contradictory sentence: {limit2}"
    );

    // Also confirm DEVELOPER.md keeps the exact same third copy.
    let dev_md_path = format!("{}/../DEVELOPER.md", env!("CARGO_MANIFEST_DIR"));
    let dev_md = std::fs::read_to_string(&dev_md_path).unwrap();
    assert!(
        dev_md.contains(limit2),
        "DEVELOPER.md example limits[2] must stay identical to names_mode.rs and recover_exits.json"
    );
    assert!(
        !dev_md.contains("or on a network without receipts"),
        "DEVELOPER.md must not contain the old contradictory text"
    );
}

// ── Round 48: follow-ups from the round 46 review (per-token completeness, repair missing words) ──

#[test]
fn r48_one_completeness_check_per_token_and_empty_current_menu_with_events() {
    let recipient = [0x81u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let denom0 = DENOM;
    let denom1 = DENOM * 10;
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;
    let fee_x = 100_000_000_000_000u128;
    let fee_y = 200_000_000_000_000u128;

    // Case 1: E1 [[a, b], [x]], E2 [[b, a], [x]], E3 [[a, b], [y]] (current).
    // Lagging RPC returns only E1 -> denom 0 matches [a, b], denom 1 mismatches [x] vs [y].
    // Token completeness must fail once for the whole token: "incomplete" note fires,
    // and denom 0 fee a gets words_text: null (NEVER choice-1 words), while fee 0 keeps choice-0 words.
    {
        let mut w = recover_world("r48-e1e2e3-lag", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [
                        {
                            "value": denom0.to_string(),
                            "relay_fee_menu": [
                                { "value": fee_a.to_string() },
                                { "value": fee_b.to_string() }
                            ],
                            "relay_fee_menu_read": true,
                            "withdraw_fee": "0"
                        },
                        {
                            "value": denom1.to_string(),
                            "relay_fee_menu": [
                                { "value": fee_y.to_string() }
                            ],
                            "relay_fee_menu_read": true,
                            "withdraw_fee": "0"
                        }
                    ]
                }]
            }),
        ));
        let (_, e_a, _, leaf_a) = r40_derive(&w, &w.pub_written, &recipient, fee_a, 0);
        let (_, e_0, _, leaf_0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            // Lagging RPC returns only E1 [[a, b], [x]].
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b], &[fee_x]], BASE + 5));
            x.leaves.extend([leaf_a, leaf_0]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_a, leaf_0], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 2, "{res}");
        assert!(
            res["note"].as_str().unwrap_or("").contains("log history looks incomplete"),
            "mismatched denom 1 must trigger incomplete-history note: {res}"
        );
        let sbs = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        let rec_0 = sbs.iter().find(|r| r["exit_commitment"] == hex0x(&e_0)).unwrap();

        let choice_1_words = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 1,
            }
            .digest(),
        );
        assert!(
            rec_a["words_text"].is_null(),
            "incomplete token history must never give choice-1 words ({choice_1_words}): {rec_a}"
        );
        assert!(
            rec_a["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("the history and the vault's current menu disagree"),
            "expected disagree words_note: {rec_a}"
        );
        let st_a = ok(&w.b.send_back_status(rec_a["id"].as_str().unwrap().to_owned()));
        assert!(st_a["words_text"].is_null(), "{st_a}");
        assert_eq!(st_a["words_note"], rec_a["words_note"], "{st_a}");

        let expected_0 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 0,
            }
            .digest(),
        );
        assert_eq!(rec_0["words_text"], expected_0, "{rec_0}");
        assert!(rec_0["words_note"].is_null(), "{rec_0}");
    }

    // Case 2: empty current menu with events (E1 [[a, b]], E2 [[b, a]], E3 [[]] current).
    // Lagging RPC returns only E1 [[a, b]] -> must NOT pass the completeness check!
    {
        let mut w = recover_world("r48-empty-cur-with-events", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": denom0.to_string(),
                        "relay_fee_menu": [],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let (_, e_a, _, leaf_a) = r40_derive(&w, &w.pub_written, &recipient, fee_a, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.push(leaf_a);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 1, "{res}");
        assert!(
            res["note"].as_str().unwrap_or("").contains("log history looks incomplete"),
            "empty current menu with lagging non-empty event must emit incomplete note: {res}"
        );
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored["exit_commitment"], hex0x(&e_a));
        assert!(
            stored["words_text"].is_null(),
            "empty current menu with lagging event must give null words_text: {stored}"
        );
        assert!(
            stored["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("the history and the vault's current menu disagree"),
            "expected disagree words_note: {stored}"
        );
        let st = ok(&w.b.send_back_status(stored["id"].as_str().unwrap().to_owned()));
        assert!(st["words_text"].is_null(), "{st}");
        assert_eq!(st["words_note"], stored["words_note"], "{st}");

        // Once the RPC also returns E3 [[]], latest event matches empty current menu -> no incomplete note.
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[]], BASE + 15));
        }
        let res_ok = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert!(
            res_ok["note"].is_null(),
            "complete history ending in [[]] matching empty current menu must emit no incomplete note: {res_ok}"
        );
    }

    // Case 3: token with NO events at all and all-empty menus keeps today's answer (no incomplete note).
    {
        let mut w = recover_world("r48-no-events-empty-menus", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [
                        {
                            "value": denom0.to_string(),
                            "relay_fee_menu": [],
                            "relay_fee_menu_read": true,
                            "withdraw_fee": "0"
                        },
                        {
                            "value": denom1.to_string(),
                            "relay_fee_menu": [],
                            "relay_fee_menu_read": true,
                            "withdraw_fee": "0"
                        }
                    ]
                }]
            }),
        ));
        let (_, e_0, _, leaf_0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.leaves.push(leaf_0);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_0], BASE + 50));
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 1, "{res}");
        assert!(res["note"].is_null(), "no events with all-empty menus must emit no note: {res}");
        assert!(res["notes"].as_array().unwrap().is_empty(), "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored["exit_commitment"], hex0x(&e_0));
        let expected_0 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 0,
            }
            .digest(),
        );
        assert_eq!(stored["words_text"], expected_0, "{stored}");
        assert!(stored["words_note"].is_null(), "{stored}");
    }
}

#[test]
fn r48_recover_exits_fills_missing_words_on_recovered_records_only() {
    let recipient = [0x82u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;

    let set_two_choice_reg = |w: &mut RecoverWorld| {
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [
                            { "value": fee_a.to_string() },
                            { "value": fee_b.to_string() }
                        ],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
    };

    // Case 1: recovered record stored with words_text: null while eth_getLogs failed gets its
    // words_text filled in (and words_note cleared) on a later run that confirms the choice,
    // changing NOTHING ELSE in the stored record.
    {
        let mut w = recover_world("r48-fill-words", true);
        set_two_choice_reg(&mut w);
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.fail_logs_topic.insert(
                crate::vault::relay_fee_menu_set_topic(),
                "eth_getLogs temporary failure".to_owned(),
            );
            x.leaves.push(leaf_b);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
        }

        // Run 1: eth_getLogs fails -> record stored with words_text: null and unread words_note.
        let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r1["added"], 1, "{r1}");
        let before = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(before["source"], "recovered");
        assert_eq!(before["exit_commitment"], hex0x(&e_b));
        assert!(before["words_text"].is_null(), "{before}");
        assert!(
            before["words_note"]
                .as_str()
                .unwrap_or("")
                .contains("the relay-fee menu history could not be read in full"),
            "{before}"
        );

        // Run 2: logs now answer with complete history [[a, b]] -> choice 2 confirmed!
        {
            let mut x = w.eth.lock().unwrap();
            x.fail_logs_topic.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
        }
        let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r2["added"], 0, "{r2}");
        assert!(r2["note"].is_null(), "{r2}");
        let repaired = r2["repaired"].as_array().unwrap();
        assert_eq!(repaired.len(), 1, "expected 1 words repair entry: {r2}");
        assert_eq!(repaired[0]["id"], before["id"]);
        assert_eq!(r2["found"][0]["repaired"], true, "{r2}");
        assert!(
            r2["found"][0]["repair_note"].as_str().unwrap_or("").contains("compare words"),
            "{r2}"
        );

        let after = w.b.store().load().unwrap()["send_backs"][0].clone();
        let expected_words = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 2,
            }
            .digest(),
        );
        assert_eq!(after["words_text"], expected_words, "{after}");
        assert!(after["words_note"].is_null(), "{after}");

        // Verify NOTHING ELSE in the stored record changed.
        let mut before_stripped = before.clone();
        let mut after_stripped = after.clone();
        before_stripped.as_object_mut().unwrap().remove("words_text");
        before_stripped.as_object_mut().unwrap().remove("words_note");
        after_stripped.as_object_mut().unwrap().remove("words_text");
        after_stripped.as_object_mut().unwrap().remove("words_note");
        assert_eq!(
            after_stripped, before_stripped,
            "filling in missing words must not change any other field in the stored record"
        );

        let st = ok(&w.b.send_back_status(after["id"].as_str().unwrap().to_owned()));
        assert_eq!(st["words_text"], expected_words, "{st}");
        assert!(st["words_note"].is_null(), "{st}");

        // Run 3: idempotent — already has words, so repaired is empty and record stays identical.
        let after_r2 = w.b.store().load().unwrap()["send_backs"][0].clone();
        let r3 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r3["added"], 0, "{r3}");
        assert!(r3["repaired"].as_array().unwrap().is_empty(), "{r3}");
        assert_eq!(w.b.store().load().unwrap()["send_backs"][0], after_r2);
    }

    // Case 2: a stored recovered record with non-null words_text keeps them (never overwritten).
    {
        let mut w = recover_world("r48-keep-nonnull-words", true);
        set_two_choice_reg(&mut w);
        let (_, e_b, nf_b, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.push(leaf_b);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
        }
        let existing_rec = json!({
            "id": "sb-old-words",
            "created": 123456,
            "deployment": w.b.cfg.deployment.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": w.b.cfg.deployment.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 2,
            "fee_from": Value::Null,
            "max_relay_fee": fee_b.to_string(),
            "withdraw_fee": "0",
            "key_index": 0,
            "index_key": format!("sendback/{}/{}/{}/{}/{}", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient), fee_b),
            "exit_commitment": hex0x(&e_b),
            "release_nullifier": hex0x(&nf_b),
            "exit_leaf": hex0x(&leaf_b),
            "words_text": "existing · words · never · replaced",
            "words_note": Value::Null,
            "burn_block": Value::Null,
            "scanned_to": 0,
            "stage": "burned",
            "source": "recovered",
        });
        {
            let mut all = w.b.store().load().unwrap();
            all["send_backs"] = json!([existing_rec.clone()]);
            w.b.store().save(&all).unwrap();
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 0, "{res}");
        assert!(res["repaired"].as_array().unwrap().is_empty(), "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
        assert_eq!(stored, existing_rec, "stored record with non-null words must never be overwritten");
    }

    // Case 3: a non-recovered record (missing source or source != "recovered") with words_text: null
    // is NEVER changed.
    {
        let mut w = recover_world("r48-keep-nonrecovered", true);
        set_two_choice_reg(&mut w);
        let (_, e_b0, nf_b0, leaf_b0) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        let (_, e_b1, nf_b1, leaf_b1) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 1);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.extend([leaf_b0, leaf_b1]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b0, leaf_b1], BASE + 50));
        }
        let planned_no_source = json!({
            "id": "sb-planned-nosrc",
            "created": 123456,
            "deployment": w.b.cfg.deployment.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": w.b.cfg.deployment.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 2,
            "max_relay_fee": fee_b.to_string(),
            "withdraw_fee": "0",
            "key_index": 0,
            "index_key": format!("sendback/{}/{}/{}/{}/{}", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient), fee_b),
            "exit_commitment": hex0x(&e_b0),
            "release_nullifier": hex0x(&nf_b0),
            "exit_leaf": hex0x(&leaf_b0),
            "words_text": Value::Null,
            "words_note": "keep this note untouched",
            "burn_block": Value::Null,
            "scanned_to": 0,
            "stage": "burned",
        });
        let other_source = json!({
            "id": "sb-other-src",
            "created": 123457,
            "deployment": w.b.cfg.deployment.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": w.b.cfg.deployment.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 2,
            "max_relay_fee": fee_b.to_string(),
            "withdraw_fee": "0",
            "key_index": 1,
            "index_key": format!("sendback/{}/{}/{}/{}/{}", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient), fee_b),
            "exit_commitment": hex0x(&e_b1),
            "release_nullifier": hex0x(&nf_b1),
            "exit_leaf": hex0x(&leaf_b1),
            "words_text": Value::Null,
            "words_note": "keep this note too",
            "burn_block": Value::Null,
            "scanned_to": 0,
            "stage": "burned",
            "source": "planned",
        });
        {
            let mut all = w.b.store().load().unwrap();
            all["send_backs"] = json!([planned_no_source.clone(), other_source.clone()]);
            w.b.store().save(&all).unwrap();
        }
        let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(res["added"], 0, "{res}");
        assert!(res["repaired"].as_array().unwrap().is_empty(), "{res}");
        let stored = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        assert_eq!(stored[0], planned_no_source, "record without source must never be changed");
        assert_eq!(stored[1], other_source, "record with source != recovered must never be changed");
    }
}

#[test]
fn r48_recover_exits_earlier_menu_disagree_branch_gives_null_words_and_disagree_note() {
    let mut w = recover_world("r48-earlier-disagree", true);
    let recipient = [0x83u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_cur = 50_000_000_000_000u128;
    let fee_old_1 = 15_000_000_000_000u128;
    let fee_old_2 = 25_000_000_000_000u128;

    let (_, e_old2, _, leaf_old2) = r40_derive(&w, &w.pub_written, &recipient, fee_old_2, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        // Vault's current menu is [fee_cur], but RPC returns only earlier event [[fee_old_1, fee_old_2]].
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_old_1, fee_old_2]], BASE + 5));
        x.leaves.push(leaf_old2);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_old2], BASE + 50));
    }

    // Direct spec-level check on the earlier-menu "disagree" branch in build_exit_candidate_specs.
    let d = w.b.cfg.deployment.clone();
    let reg = w.b.registry_now().unwrap();
    let hist = w.b.relay_fee_menu_history(&d).unwrap();
    let (specs, skipped) =
        names_mode::build_exit_candidate_specs(&d, &w.cfg_id, &reg, Some(&hist), &[recipient], false);
    assert_eq!(skipped, 0);
    let old2_spec = specs.iter().find(|s| s.fee == fee_old_2).expect("earlier fee_old_2 spec");
    assert_eq!(old2_spec.fee_choice, None);
    assert_eq!(old2_spec.fee_from, Some("earlier menu"));
    assert_eq!(old2_spec.words_fee_choice, None);
    assert_eq!(old2_spec.words_note, Some(names_mode::WORDS_NOTE_HISTORY_DISAGREES));

    // End-to-end recover_exits: recovers the earlier-menu exit with words_text: null and disagree note.
    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 1, "{res}");
    assert_eq!(res["found"][0]["exit_commitment"], hex0x(&e_old2));
    assert!(res["found"][0]["fee_choice"].is_null(), "{res}");
    assert_eq!(res["found"][0]["fee_from"], "earlier menu", "{res}");
    assert!(
        res["note"].as_str().unwrap_or("").contains("log history looks incomplete"),
        "{res}"
    );
    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert!(stored["words_text"].is_null(), "earlier-menu disagree branch must give null words_text: {stored}");
    assert_eq!(stored["words_note"], names_mode::WORDS_NOTE_HISTORY_DISAGREES, "{stored}");
    let st = ok(&w.b.send_back_status(stored["id"].as_str().unwrap().to_owned()));
    assert!(st["words_text"].is_null(), "{st}");
    assert_eq!(st["words_note"], names_mode::WORDS_NOTE_HISTORY_DISAGREES, "{st}");

    // Once the RPC catches up with the latest event [[fee_cur]], history is complete and fee_old_2
    // has unique position 1 (choice 2), so the follow-up run fills in choice-2 words and clears words_note.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_cur]], BASE + 10));
    }
    let res2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res2["added"], 0, "{res2}");
    assert!(res2["note"].is_null(), "{res2}");
    assert_eq!(res2["repaired"].as_array().unwrap().len(), 1, "{res2}");
    let expected_choice2 = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 2,
        }
        .digest(),
    );
    let stored2 = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(stored2["words_text"], expected_choice2, "{stored2}");
    assert!(stored2["words_note"].is_null(), "{stored2}");
}

// ── Round 49: follow-ups from the round 48 review (no guessed words anywhere) ──

#[test]
fn r49_unread_menu_row_withholds_words_and_later_normal_run_fills_them_in() {
    let recipient = [0x91u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let eth_addr = eth::addr_hex(&[0u8; 20]);
    let denom0 = DENOM;
    let denom1 = DENOM * 10;
    let denom2 = DENOM * 100;
    let denom3 = DENOM * 1000;
    let fee_m = 10_000_000_000_000u128;
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;
    let fee_c = 75_000_000_000_000u128;

    // 4-denomination case: LEZ is unreadable, so vault read fetched only 3 menus (lib.rs unwrap_or(3)),
    // leaving denom3 marked relay_fee_menu_read: false and relay_fee_menu: [].
    // E1 [[m],[m],[m],[a,b,c]], E2 [[m],[m],[m],[b,a,c]] (current).
    // Run 1: LEZ unreadable, RPC returns only E1.
    //   - denom3 fee a (which actually swapped to choice 2 in E2) must get words_text: null + unread note,
    //     NEVER wrong choice-1 words;
    //   - denom3 fee c (stable choice 3) also gets words_text: null + unread note because denom3's menu was not read;
    //   - denom3 fee 0 keeps choice-0 words.
    // Run 2: later normal run (LEZ readable, all 4 menus read, both E1 & E2 returned):
    //   - fee c gets choice-3 words filled in through round 48's repair;
    //   - fee a stays words_text: null (because a moved position between E1 and E2);
    //   - fee 0 stays untouched.
    {
        let mut w = recover_world("r49-unread-4denom-swap", true);
        let vault_3_menus = json!({
            "exits_possible": true,
            "tokens": [{
                "eth_token": eth_addr,
                "registered": true,
                "denoms": [denom0.to_string(), denom1.to_string(), denom2.to_string(), denom3.to_string()],
                "deposit_fees": ["0", "0", "0", "0"],
                "withdraw_fees": ["0", "0", "0", "0"],
                "relay_fee_menu": [
                    [fee_m.to_string()],
                    [fee_m.to_string()],
                    [fee_m.to_string()],
                ],
                "counters": [{ "deposits": 0 }, { "deposits": 0 }, { "deposits": 0 }, { "deposits": 0 }],
                "cap": {},
            }]
        });
        let shaped_lez_down = crate::shape_registry(
            &w.b.cfg.deployment,
            None,
            Some(&vault_3_menus),
            None,
            None,
            None,
            true,
            None,
            &["Logos bridge: unreachable".to_owned()],
            false,
            "test-eth",
            "test-lez",
        );
        let shaped_denoms = shaped_lez_down["tokens"][0]["denoms"].as_array().unwrap();
        assert_eq!(shaped_denoms.len(), 4, "{shaped_lez_down}");
        assert_eq!(shaped_denoms[0]["relay_fee_menu_read"], true);
        assert_eq!(shaped_denoms[1]["relay_fee_menu_read"], true);
        assert_eq!(shaped_denoms[2]["relay_fee_menu_read"], true);
        assert_eq!(shaped_denoms[3]["relay_fee_menu_read"], false);
        assert!(shaped_denoms[3]["relay_fee_menu"].as_array().unwrap().is_empty());

        w.b.registry_cache = Some((util::now_ms(), shaped_lez_down.clone()));

        let derive_d3 = |fee: u128| -> ([u8; 32], [u8; 32]) {
            let ctx = wallet::exit_context(&w.cfg_id, &[0u8; 20], denom3, &recipient, fee);
            let k = r40_exit_secret(&w.pub_written, &to_hex(&ctx), 0);
            let e = wallet::exit_commitment(&k, &recipient, &[0u8; 20], denom3, fee, &w.cfg_id);
            let leaf = exit_leaf(&w.cfg_id, &[0u8; 20], denom3, &e);
            (e, leaf)
        };
        let (e_a, leaf_a) = derive_d3(fee_a);
        let (e_c, leaf_c) = derive_d3(fee_c);
        let (e_0, leaf_0) = derive_d3(0);

        // LEZ is down and RPC returns only E1 [[m],[m],[m],[a,b,c]].
        w.net
            .0
            .lock()
            .unwrap()
            .fail_next
            .entry("getLastBlockId".into())
            .or_default()
            .push_back(Some(Problem::new("refused", "Logos down".into())));
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(
                &[0u8; 20],
                &[&[fee_m], &[fee_m], &[fee_m], &[fee_a, fee_b, fee_c]],
                BASE + 5,
            ));
            x.leaves.extend([leaf_a, leaf_c, leaf_0]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_a, leaf_c, leaf_0], BASE + 50));
        }

        let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r1["added"], 3, "{r1}");
        // Completeness check skips denom3 (unread), so no "log history looks incomplete" note fires.
        assert!(
            !r1["note"].as_str().unwrap_or("").contains("log history looks incomplete"),
            "{r1}"
        );

        let sbs1 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        let rec_c1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_c)).unwrap();
        let rec_01 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_0)).unwrap();

        assert!(rec_a1["fee_choice"].is_null(), "unread row fee a must store fee_choice: null: {rec_a1}");
        assert_eq!(rec_a1["fee_from"], "earlier menu", "unread row fee a comes from earlier-menu history: {rec_a1}");
        assert!(rec_a1["words_text"].is_null(), "unread row fee a must get null words: {rec_a1}");
        assert_eq!(rec_a1["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{rec_a1}");
        assert!(rec_c1["fee_choice"].is_null(), "unread row fee c must store fee_choice: null: {rec_c1}");
        assert_eq!(rec_c1["fee_from"], "earlier menu", "unread row fee c comes from earlier-menu history: {rec_c1}");
        assert!(rec_c1["words_text"].is_null(), "unread row fee c must get null words: {rec_c1}");
        assert_eq!(rec_c1["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{rec_c1}");

        let expected_0 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 0,
            }
            .digest(),
        );
        assert_eq!(rec_01["words_text"], expected_0, "fee 0 stays choice 0: {rec_01}");
        assert!(rec_01["words_note"].is_null(), "{rec_01}");

        let st_a1 = ok(&w.b.send_back_status(rec_a1["id"].as_str().unwrap().to_owned()));
        assert!(st_a1["words_text"].is_null(), "{st_a1}");
        assert_eq!(st_a1["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{st_a1}");
        let rec_a_before_r2 = w.b.store().load().unwrap()["send_backs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["exit_commitment"] == hex0x(&e_a))
            .unwrap()
            .clone();

        // Run 2: LEZ is back up, all 4 menus read ([m],[m],[m],[b,a,c]), and RPC returns E1 + E2.
        let lez_up = json!({
            "tokens": [{
                "eth_token": eth_addr,
                "registered": true,
                "denoms": [denom0.to_string(), denom1.to_string(), denom2.to_string(), denom3.to_string()],
                "claims": [0, 0, 0, 0],
                "burns": [0, 0, 0, 0],
            }]
        });
        let vault_4_menus = json!({
            "exits_possible": true,
            "tokens": [{
                "eth_token": eth_addr,
                "registered": true,
                "denoms": [denom0.to_string(), denom1.to_string(), denom2.to_string(), denom3.to_string()],
                "deposit_fees": ["0", "0", "0", "0"],
                "withdraw_fees": ["0", "0", "0", "0"],
                "relay_fee_menu": [
                    [fee_m.to_string()],
                    [fee_m.to_string()],
                    [fee_m.to_string()],
                    [fee_b.to_string(), fee_a.to_string(), fee_c.to_string()],
                ],
                "counters": [{ "deposits": 0 }, { "deposits": 0 }, { "deposits": 0 }, { "deposits": 0 }],
                "cap": {},
            }]
        });
        let shaped_normal = crate::shape_registry(
            &w.b.cfg.deployment,
            Some(&lez_up),
            Some(&vault_4_menus),
            None,
            None,
            None,
            false,
            None,
            &[],
            false,
            "test-eth",
            "test-lez",
        );
        w.b.registry_cache = Some((util::now_ms(), shaped_normal));
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.push(relay_fee_menu_log(
                &[0u8; 20],
                &[&[fee_m], &[fee_m], &[fee_m], &[fee_b, fee_a, fee_c]],
                BASE + 15,
            ));
        }

        let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r2["added"], 0, "{r2}");
        assert!(r2["note"].is_null(), "{r2}");
        let repaired = r2["repaired"].as_array().unwrap();
        assert_eq!(repaired.len(), 1, "only stable fee c should be filled in: {r2}");
        assert_eq!(repaired[0]["id"], rec_c1["id"]);
        assert_eq!(repaired[0]["note"], "compare words filled in from the relay-fee menu history");

        let sbs2 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        let rec_c2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_c)).unwrap();
        let rec_02 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_0)).unwrap();

        assert!(rec_a2["words_text"].is_null(), "moved fee a must stay null: {rec_a2}");
        assert_eq!(
            rec_a2["words_note"],
            names_mode::WORDS_NOTE_MOVED_POSITION,
            "normal run that read the row must refresh stale words_note to moved position: {rec_a2}"
        );
        let mut a1_stripped = rec_a_before_r2.clone();
        let mut a2_stripped = rec_a2.clone();
        a1_stripped.as_object_mut().unwrap().remove("words_note");
        a2_stripped.as_object_mut().unwrap().remove("words_note");
        assert_eq!(
            a2_stripped, a1_stripped,
            "refreshing words_note must not change any other field on fee a"
        );
        let found_a2 = r2["found"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["exit_commitment"] == hex0x(&e_a))
            .unwrap();
        assert_eq!(found_a2["repaired"], false, "note-only refresh must not set repaired: {found_a2}");
        assert!(found_a2["repair_note"].is_null(), "{found_a2}");
        let st_a2 = ok(&w.b.send_back_status(rec_a2["id"].as_str().unwrap().to_owned()));
        assert!(st_a2["words_text"].is_null(), "{st_a2}");
        assert_eq!(st_a2["words_note"], names_mode::WORDS_NOTE_MOVED_POSITION, "{st_a2}");

        let expected_c = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 3,
            }
            .digest(),
        );
        assert_eq!(rec_c2["fee_choice"], 3, "stable fee c gets confirmed fee_choice 3: {rec_c2}");
        assert!(
            rec_c2["fee_from"].is_null(),
            "stable fee c on current menu must clear stale earlier-menu fee_from to null: {rec_c2}"
        );
        assert_eq!(rec_c2["words_text"], expected_c, "stable fee c gets choice-3 words: {rec_c2}");
        assert!(rec_c2["words_note"].is_null(), "{rec_c2}");
        assert_eq!(rec_02["words_text"], expected_0, "{rec_02}");

        let st_c2 = ok(&w.b.send_back_status(rec_c2["id"].as_str().unwrap().to_owned()));
        assert!(st_c2["fee_from"].is_null(), "{st_c2}");
        assert_eq!(st_c2["words_text"], expected_c, "{st_c2}");
        assert!(st_c2["words_note"].is_null(), "{st_c2}");

        // Run 3a: unread-row run (LEZ down again, relay_fee_menu_read: false on denom3) must leave
        // fee a's refreshed words_note unchanged, change no other field, and add nothing to repaired.
        w.b.registry_cache = Some((util::now_ms(), shaped_lez_down.clone()));
        w.net
            .0
            .lock()
            .unwrap()
            .fail_next
            .entry("getLastBlockId".into())
            .or_default()
            .push_back(Some(Problem::new("refused", "Logos down again".into())));
        let r3a = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r3a["added"], 0, "{r3a}");
        assert!(r3a["repaired"].as_array().unwrap().is_empty(), "{r3a}");
        let sbs3a = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a3a = sbs3a.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        assert_eq!(rec_a3a, rec_a2, "unread-row run must leave fee a's record and words_note unchanged");

        // Run 3b: partial-mode run (vault read failed) must also leave fee a's refreshed words_note
        // unchanged, change no other field, and add nothing to repaired.
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "problems": ["Ethereum vault: timed out"],
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [
                        { "value": denom0.to_string(), "relay_fee_menu": [], "relay_fee_menu_read": false, "withdraw_fee": "0" },
                        { "value": denom1.to_string(), "relay_fee_menu": [], "relay_fee_menu_read": false, "withdraw_fee": "0" },
                        { "value": denom2.to_string(), "relay_fee_menu": [], "relay_fee_menu_read": false, "withdraw_fee": "0" },
                        { "value": denom3.to_string(), "relay_fee_menu": [], "relay_fee_menu_read": false, "withdraw_fee": "0" }
                    ]
                }]
            }),
        ));
        let r3b = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r3b["added"], 0, "{r3b}");
        assert!(r3b["repaired"].as_array().unwrap().is_empty(), "{r3b}");
        let sbs3b = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a3b = sbs3b.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        assert_eq!(rec_a3b, rec_a2, "partial-mode run must leave fee a's record and words_note unchanged");
    }
}

#[test]
fn r49_partial_mode_withholds_words_and_later_normal_run_fills_them_in() {
    let recipient = [0x92u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;
    let fee_c = 75_000_000_000_000u128;
    let fee_old = 15_000_000_000_000u128;

    let mut w = recover_world("r49-partial-mode-words", true);
    // Run 1: partial mode (vault read failed -> vault: null, partial: true).
    // History has E0 [[old]], E1 [[a, b, c]], and E2 [[b, a, c]] (current) — lagging RPC returns only E0 and E1.
    // In partial mode, latest event E1 is treated as the current menu for fee scanning,
    // so fee a would wrongly get choice 1 unless partial mode withholds words for all non-zero fees.
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "partial": true,
            "vault": null,
            "problems": ["Ethereum vault: timed out"],
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [],
                    "relay_fee_menu_read": false,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    let (_, e_a, _, leaf_a) = r40_derive(&w, &w.pub_written, &recipient, fee_a, 0);
    let (_, e_c, _, leaf_c) = r40_derive(&w, &w.pub_written, &recipient, fee_c, 0);
    let (_, e_old, _, leaf_old) = r40_derive(&w, &w.pub_written, &recipient, fee_old, 0);
    let (_, e_0, _, leaf_0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_old]], BASE + 2));
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b, fee_c]], BASE + 5));
        x.leaves.extend([leaf_a, leaf_c, leaf_old, leaf_0]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a, leaf_c, leaf_old, leaf_0], BASE + 50));
    }

    let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r1["added"], 4, "{r1}");

    let sbs1 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    let rec_a1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
    let rec_c1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_c)).unwrap();
    let rec_old1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_old)).unwrap();
    let rec_01 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_0)).unwrap();

    for (label, rec) in [("a", rec_a1), ("c", rec_c1), ("old", rec_old1)] {
        assert!(rec["fee_choice"].is_null(), "partial mode must store fee_choice: null for fee {label}: {rec}");
        assert!(rec["words_text"].is_null(), "partial mode must withhold words for fee {label}: {rec}");
        assert_eq!(
            rec["words_note"],
            names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD,
            "partial mode must set current-menu-unread words_note for fee {label}: {rec}"
        );
        let st = ok(&w.b.send_back_status(rec["id"].as_str().unwrap().to_owned()));
        assert!(st["words_text"].is_null(), "{st}");
        assert_eq!(st["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{st}");
    }
    let expected_0 = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 0,
        }
        .digest(),
    );
    assert_eq!(rec_01["fee_choice"], 0, "fee 0 keeps choice 0 in partial mode: {rec_01}");
    assert_eq!(rec_01["words_text"], expected_0, "fee 0 stays choice 0 in partial mode: {rec_01}");
    assert!(rec_01["words_note"].is_null(), "{rec_01}");

    // Run 2: later normal run (vault readable with current menu [b, a, c], RPC returns E0 + E1 + E2).
    // Round 48's repair fills in words for fee c (choice 3) and fee old (earlier menu, unique choice 1),
    // while fee a (moved between E1 and E2) stays null and fee 0 stays untouched.
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [
                        { "value": fee_b.to_string() },
                        { "value": fee_a.to_string() },
                        { "value": fee_c.to_string() }
                    ],
                    "relay_fee_menu_read": true,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_b, fee_a, fee_c]], BASE + 15));
    }

    let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r2["added"], 0, "{r2}");
    assert!(r2["note"].is_null(), "{r2}");
    let repaired = r2["repaired"].as_array().unwrap();
    assert_eq!(repaired.len(), 2, "expected c and old filled in: {r2}");
    let repaired_ids: Vec<&str> = repaired.iter().filter_map(|e| e["id"].as_str()).collect();
    assert!(repaired_ids.contains(&rec_c1["id"].as_str().unwrap()), "{repaired:?}");
    assert!(repaired_ids.contains(&rec_old1["id"].as_str().unwrap()), "{repaired:?}");
    for entry in repaired {
        assert_eq!(entry["note"], "compare words filled in from the relay-fee menu history", "{entry}");
    }

    let sbs2 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    let rec_a2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
    let rec_c2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_c)).unwrap();
    let rec_old2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_old)).unwrap();

    assert!(rec_a2["fee_choice"].is_null(), "moved fee a must keep fee_choice: null after normal run: {rec_a2}");
    assert!(rec_a2["words_text"].is_null(), "moved fee a must stay null after normal run: {rec_a2}");
    assert_eq!(rec_a2["words_note"], names_mode::WORDS_NOTE_MOVED_POSITION, "{rec_a2}");
    let expected_c = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 3,
        }
        .digest(),
    );
    let expected_old = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 1,
        }
        .digest(),
    );
    assert_eq!(rec_c2["fee_choice"], 3, "words repair must fill null fee_choice to confirmed choice 3: {rec_c2}");
    assert_eq!(rec_c2["words_text"], expected_c, "{rec_c2}");
    assert!(rec_c2["words_note"].is_null(), "{rec_c2}");
    assert!(rec_old2["fee_choice"].is_null(), "earlier-menu fee old keeps fee_choice: null: {rec_old2}");
    assert_eq!(rec_old2["words_text"], expected_old, "{rec_old2}");
    assert!(rec_old2["words_note"].is_null(), "{rec_old2}");
}

#[test]
fn r49_recover_exits_repairs_both_reverted_and_missing_words_lists_both_in_repaired() {
    let recipient = [0x93u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;

    let mut w = recover_world("r49-both-repairs", true);
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [
                        { "value": fee_a.to_string() },
                        { "value": fee_b.to_string() }
                    ],
                    "relay_fee_menu_read": true,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));

    let (_, e_b, nf_b, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
        x.leaves.push(leaf_b);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_b], BASE + 50));
    }

    // Stored recovered send-back currently stuck at "reverted" AND missing compare words.
    let existing_rec = json!({
        "id": "sb-reverted-and-nowords",
        "created": 123456,
        "deployment": w.b.cfg.deployment.name,
        "account": w.pub_written,
        "symbol": "ETH",
        "decimals": 18,
        "eth_token": eth::addr_hex(&[0u8; 20]),
        "definition": w.b.cfg.deployment.tokens[0].definition,
        "denom_index": 0,
        "denom": DENOM.to_string(),
        "recipient": recipient_hex,
        "fee_choice": 2,
        "fee_from": Value::Null,
        "max_relay_fee": fee_b.to_string(),
        "withdraw_fee": "0",
        "key_index": 0,
        "index_key": format!(
            "sendback/{}/{}/{}/{}/{}",
            w.pub_written,
            eth::addr_hex(&[0u8; 20]),
            DENOM,
            eth::addr_hex(&recipient),
            fee_b
        ),
        "exit_commitment": hex0x(&e_b),
        "release_nullifier": hex0x(&nf_b),
        "exit_leaf": hex0x(&leaf_b),
        "words_text": Value::Null,
        "words_note": names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD,
        "burn_block": 120,
        "scanned_to": 120,
        "stage": "reverted",
        "source": "recovered",
    });
    {
        let mut all = w.b.store().load().unwrap();
        all["send_backs"] = json!([existing_rec]);
        w.b.store().save(&all).unwrap();
    }

    let res = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(res["added"], 0, "{res}");
    let repaired = res["repaired"].as_array().unwrap();
    assert_eq!(repaired.len(), 2, "must list BOTH reverted and missing-words repairs in repaired: {res}");

    assert_eq!(repaired[0]["id"], "sb-reverted-and-nowords");
    assert_eq!(repaired[0]["kind"], "send_back");
    assert_eq!(repaired[0]["from_stage"], "reverted");
    assert_eq!(repaired[0]["stage"], "burned");
    assert_eq!(repaired[0]["note"], "this send-back was shown as reverted; its burn did apply");
    assert!(repaired[0].get("repair_note").is_none(), "repaired entry must use note, not repair_note: {repaired:?}");

    assert_eq!(repaired[1]["id"], "sb-reverted-and-nowords");
    assert_eq!(repaired[1]["kind"], "send_back");
    assert_eq!(repaired[1]["from_stage"], "burned");
    assert_eq!(repaired[1]["stage"], "burned");
    assert_eq!(repaired[1]["note"], "compare words filled in from the relay-fee menu history");
    assert!(repaired[1].get("repair_note").is_none(), "repaired entry must use note, not repair_note: {repaired:?}");

    assert_eq!(res["found"][0]["repaired"], true, "{res}");
    let found_note = res["found"][0]["repair_note"].as_str().unwrap_or("");
    assert_eq!(
        found_note,
        "this send-back was shown as reverted; its burn did apply; compare words filled in from the relay-fee menu history",
        "found[0].repair_note should be the two repair notes joined with '; ': {res}"
    );

    let stored = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(stored["stage"], "burned", "{stored}");
    let expected_choice2 = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 2,
        }
        .digest(),
    );
    assert_eq!(stored["words_text"], expected_choice2, "{stored}");
    assert!(stored["words_note"].is_null(), "{stored}");

    // Subsequent run is idempotent.
    let res2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert!(res2["repaired"].as_array().unwrap().is_empty(), "{res2}");
}

#[test]
fn r49_exit_recovery_limits_three_copies_are_equal_and_docs_match() {
    let code_limits = names_mode::exit_recovery_limits();

    let fx_path = format!("{}/../../fixtures/v2-demo/recover_exits.json", env!("CARGO_MANIFEST_DIR"));
    let fx: Value = serde_json::from_str(&std::fs::read_to_string(&fx_path).unwrap()).unwrap();
    let fx_limits = fx["value"]["limits"].clone();

    let dev_md_path = format!("{}/../DEVELOPER.md", env!("CARGO_MANIFEST_DIR"));
    let dev_md = std::fs::read_to_string(&dev_md_path).unwrap();
    let marker = "Example answer (`modules/fixtures/v2-demo/recover_exits.json`):";
    let after_marker = dev_md
        .split_once(marker)
        .expect("DEVELOPER.md must contain recover_exits example marker")
        .1;
    let json_start = after_marker
        .find("```json\n")
        .expect("recover_exits example must have a ```json block")
        + "```json\n".len();
    let json_end = after_marker[json_start..]
        .find("\n```")
        .expect("recover_exits ```json block must close");
    let dev_example: Value = serde_json::from_str(&after_marker[json_start..json_start + json_end])
        .expect("recover_exits example JSON in DEVELOPER.md must parse");
    let dev_limits = dev_example["value"]["limits"].clone();

    assert_eq!(code_limits, fx_limits, "exit_recovery_limits() must equal recover_exits.json");
    assert_eq!(code_limits, dev_limits, "exit_recovery_limits() must equal DEVELOPER.md example");

    let limit1 = code_limits[1].as_str().unwrap_or("");
    assert!(
        !limit1.contains("if a token with a non-empty current menu has no event"),
        "limits[1] must no longer imply the incomplete note requires a non-empty current menu: {limit1}"
    );
    assert!(
        limit1.contains("Compare words") && limit1.contains("withheld"),
        "limits[1] must say compare words are withheld: {limit1}"
    );
    assert!(
        limit1.contains("final") && limit1.contains("does not take them back"),
        "limits[1] must state that filled-in words are final: {limit1}"
    );

    assert!(
        !dev_md.contains("listed in `repaired` with `repair_note:"),
        "DEVELOPER.md must use the real field name `note` on `repaired` entries"
    );
    assert!(
        dev_md.contains("listed in `repaired` with `note:") || dev_md.contains("lists it in `repaired` with `note:"),
        "DEVELOPER.md must document `note` on `repaired` entries"
    );
    assert!(
        dev_md.contains("Filled-in compare words are final"),
        "DEVELOPER.md must include the known limit that filled-in words are final"
    );
    assert!(
        dev_md.contains("found[].repair_note") && dev_md.contains("joined with `\"; \"`"),
        "DEVELOPER.md must state that found[].repair_note joins both notes with '; '"
    );
    assert!(
        !dev_md.contains("until a later normal run fills them in"),
        "DEVELOPER.md must not promise words for a fee that moved position"
    );
    assert!(
        dev_md.matches("fills them in only when it confirms one choice").count() >= 3,
        "DEVELOPER.md must state in all three places that a later normal run fills in words only when it confirms one choice"
    );
    assert!(
        dev_md.contains("treating each token's latest event returned as its current menu"),
        "DEVELOPER.md must state that partial mode treats each token's latest event returned as its current menu"
    );
    assert!(
        dev_md.contains("its `fee_choice` and `fee_from` set to the values a freshly recovered record would get"),
        "DEVELOPER.md must state that null-fee_choice repair sets both fee_choice and fee_from to match a freshly recovered record"
    );
    assert!(
        dev_md.contains("read the token's menu history in full (passing the per-token completeness check) and read that row's menu"),
        "DEVELOPER.md must state that words_note refresh requires both a complete per-token history read and a read row menu"
    );
}

// ── Round 50: follow-ups from the round 49 review ───────────────────────────

#[test]
fn r50_refresh_stale_words_note_only_saves_without_repaired() {
    let recipient = [0xa1u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;

    let mut w = recover_world("r50-note-only-save", true);
    let (_, e_a, _, leaf_a) = r40_derive(&w, &w.pub_written, &recipient, fee_a, 0);

    // Run 1: partial mode with only E1 [[a, b]] -> stores words_text: null and current-menu-unread note.
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "partial": true,
            "vault": null,
            "problems": ["Ethereum vault: timed out"],
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [],
                    "relay_fee_menu_read": false,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
        x.leaves.push(leaf_a);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
    }

    let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r1["added"], 1, "{r1}");
    let rec1 = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec1["exit_commitment"], hex0x(&e_a));
    assert!(rec1["words_text"].is_null(), "{rec1}");
    assert_eq!(rec1["words_note"], names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD, "{rec1}");

    // Run 2: normal run (row menu read: [b, a], E1 + E2) with NO other exits to add or repair.
    // Even with added == 0 and repaired == [], the refreshed words_note must be persisted to disk.
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [
                        { "value": fee_b.to_string() },
                        { "value": fee_a.to_string() }
                    ],
                    "relay_fee_menu_read": true,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_b, fee_a]], BASE + 15));
    }

    let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r2["added"], 0, "{r2}");
    assert!(r2["repaired"].as_array().unwrap().is_empty(), "note-only refresh must not list in repaired: {r2}");
    assert_eq!(r2["found"][0]["repaired"], false, "{r2}");
    assert!(r2["found"][0]["repair_note"].is_null(), "{r2}");

    let rec2 = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert!(rec2["words_text"].is_null(), "{rec2}");
    assert_eq!(rec2["words_note"], names_mode::WORDS_NOTE_MOVED_POSITION, "{rec2}");
    let mut rec1_stripped = rec1.clone();
    let mut rec2_stripped = rec2.clone();
    rec1_stripped.as_object_mut().unwrap().remove("words_note");
    rec2_stripped.as_object_mut().unwrap().remove("words_note");
    assert_eq!(rec2_stripped, rec1_stripped, "only words_note may change on a note-only refresh");
}

#[test]
fn r50_partial_mode_null_fee_choice_and_words_repair_fills_only_nulls() {
    let recipient = [0xa2u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;

    // Case A: partial mode with E1 [[a, b]], E2 [[b, a]] current, only E1 returned.
    // Neither a nor b may store an unconfirmed fee_choice (both must be null with null words),
    // while fee 0 keeps fee_choice: 0 and choice-0 words. Readers (found[], sb_view/send_back_status)
    // work cleanly with fee_choice: null and keep max_relay_fee intact.
    {
        let mut w = recover_world("r50-partial-swap-null-choice", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "problems": ["Ethereum vault: timed out"],
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [],
                        "relay_fee_menu_read": false,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let (_, e_a, _, leaf_a) = r40_derive(&w, &w.pub_written, &recipient, fee_a, 0);
        let (_, e_b, _, leaf_b) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        let (_, e_0, _, leaf_0) = r40_derive(&w, &w.pub_written, &recipient, 0, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.extend([leaf_a, leaf_b, leaf_0]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_a, leaf_b, leaf_0], BASE + 50));
        }

        let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r1["added"], 3, "{r1}");
        let found1 = r1["found"].as_array().unwrap();
        let fa1 = found1.iter().find(|f| f["exit_commitment"] == hex0x(&e_a)).unwrap();
        let fb1 = found1.iter().find(|f| f["exit_commitment"] == hex0x(&e_b)).unwrap();
        let f01 = found1.iter().find(|f| f["exit_commitment"] == hex0x(&e_0)).unwrap();
        assert!(fa1["fee_choice"].is_null(), "found[] must have fee_choice: null for a: {fa1}");
        assert!(fb1["fee_choice"].is_null(), "found[] must have fee_choice: null for b: {fb1}");
        assert_eq!(f01["fee_choice"], 0, "found[] must keep fee_choice: 0 for fee 0: {f01}");

        let sbs1 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        let rec_b1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_b)).unwrap();
        let rec_01 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_0)).unwrap();

        assert!(rec_a1["fee_choice"].is_null(), "{rec_a1}");
        assert!(rec_a1["words_text"].is_null(), "{rec_a1}");
        assert_eq!(rec_a1["max_relay_fee"], fee_a.to_string(), "{rec_a1}");
        assert!(rec_b1["fee_choice"].is_null(), "{rec_b1}");
        assert!(rec_b1["words_text"].is_null(), "{rec_b1}");
        assert_eq!(rec_b1["max_relay_fee"], fee_b.to_string(), "{rec_b1}");

        let expected_0 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 0,
            }
            .digest(),
        );
        assert_eq!(rec_01["fee_choice"], 0, "{rec_01}");
        assert_eq!(rec_01["words_text"], expected_0, "{rec_01}");
        assert!(rec_01["words_note"].is_null(), "{rec_01}");

        // sb_view (via send_back_status and send_backs) works cleanly with fee_choice: null.
        let st_a1 = ok(&w.b.send_back_status(rec_a1["id"].as_str().unwrap().to_owned()));
        assert_eq!(st_a1["stage"], "recorded", "{st_a1}");
        assert_eq!(st_a1["relay_fee_text"], "0.000025 ETH", "{st_a1}");
        assert!(st_a1["words_text"].is_null(), "{st_a1}");
        let list = ok(&w.b.send_backs());
        assert_eq!(list["send_backs"].as_array().unwrap().len(), 3, "{list}");

        // Later normal run with E2 [[b, a]] current: both a and b moved position, so both keep
        // fee_choice: null and words_text: null, with words_note refreshed to moved position.
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [
                            { "value": fee_b.to_string() },
                            { "value": fee_a.to_string() }
                        ],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_b, fee_a]], BASE + 15));
        }
        let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r2["added"], 0, "{r2}");
        assert!(r2["repaired"].as_array().unwrap().is_empty(), "{r2}");
        let sbs2 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec_a2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_a)).unwrap();
        let rec_b2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_b)).unwrap();
        assert!(rec_a2["fee_choice"].is_null(), "{rec_a2}");
        assert!(rec_a2["words_text"].is_null(), "{rec_a2}");
        assert_eq!(rec_a2["words_note"], names_mode::WORDS_NOTE_MOVED_POSITION, "{rec_a2}");
        assert!(rec_b2["fee_choice"].is_null(), "{rec_b2}");
        assert!(rec_b2["words_text"].is_null(), "{rec_b2}");
        assert_eq!(rec_b2["words_note"], names_mode::WORDS_NOTE_MOVED_POSITION, "{rec_b2}");
    }

    // Case B: partial mode -> later normal run confirms choice -> words repair fills BOTH null
    // words_text AND null fee_choice; non-null fee_choice on an existing record is NOT overwritten
    // ("same rule: only nulls"), and private redeem in partial mode gets relay_fee_index: null.
    {
        let mut w = recover_world("r50-partial-confirm-and-only-nulls", true);
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "partial": true,
                "vault": null,
                "problems": ["Ethereum vault: timed out"],
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [],
                        "relay_fee_menu_read": false,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let (_, e_b0, _, leaf_b0) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
        let (_, e_b1, nf_b1, leaf_b1) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 1);
        let (_, e_priv, _, leaf_priv) = r40_derive(&w, &w.priv_written, &recipient, fee_b, 0);
        {
            let mut x = w.eth.lock().unwrap();
            x.logs.clear();
            x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
            x.leaves.extend([leaf_b0, leaf_b1, leaf_priv]);
            let all = x.leaves.clone();
            x.logs.push(update_log(0, &all, &[leaf_b0, leaf_b1, leaf_priv], BASE + 50));
        }

        // Pre-seed index 1 as a recovered record with words_text: null AND non-null fee_choice: 1
        // to verify the repair never overwrites a non-null fee_choice.
        let seeded_nonnull_fc = json!({
            "id": "sb-seeded-nonnull-fc",
            "created": 123456,
            "deployment": w.b.cfg.deployment.name,
            "account": w.pub_written,
            "symbol": "ETH",
            "decimals": 18,
            "eth_token": eth::addr_hex(&[0u8; 20]),
            "definition": w.b.cfg.deployment.tokens[0].definition,
            "denom_index": 0,
            "denom": DENOM.to_string(),
            "recipient": recipient_hex,
            "fee_choice": 1,
            "fee_from": Value::Null,
            "max_relay_fee": fee_b.to_string(),
            "withdraw_fee": "0",
            "key_index": 1,
            "index_key": format!("sendback/{}/{}/{}/{}/{}", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient), fee_b),
            "exit_commitment": hex0x(&e_b1),
            "release_nullifier": hex0x(&nf_b1),
            "exit_leaf": hex0x(&leaf_b1),
            "words_text": Value::Null,
            "words_note": names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD,
            "burn_block": Value::Null,
            "scanned_to": 0,
            "stage": "burned",
            "source": "recovered",
        });
        {
            let mut all = w.b.store().load().unwrap();
            all["send_backs"] = json!([seeded_nonnull_fc]);
            w.b.store().save(&all).unwrap();
        }

        // Run 1 (partial mode): index 0 is recovered with fee_choice: null and words_text: null.
        let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r1["added"], 1, "{r1}");
        let sbs1 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec0_before = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_b0)).unwrap().clone();
        assert!(rec0_before["fee_choice"].is_null(), "{rec0_before}");
        assert!(rec0_before["words_text"].is_null(), "{rec0_before}");

        // Private redeem in partial mode also gets relay_fee_index: null and found[].fee_choice: null.
        let pr1 = ok(&w.b.recover_exits(w.priv_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(pr1["added"], 1, "{pr1}");
        assert_eq!(pr1["found"][0]["exit_commitment"], hex0x(&e_priv));
        assert!(pr1["found"][0]["fee_choice"].is_null(), "{pr1}");
        let plan = w.b.store().load().unwrap()["redeems"][0].clone();
        assert!(plan["relay_fee_index"].is_null(), "partial-mode redeem must store relay_fee_index: null: {plan}");

        // Run 2 (normal mode, current [a, b], E1 [[a, b]]): confirms choice 2 for fee_b.
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [
                            { "value": fee_a.to_string() },
                            { "value": fee_b.to_string() }
                        ],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
        let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
        assert_eq!(r2["added"], 0, "{r2}");
        assert_eq!(r2["repaired"].as_array().unwrap().len(), 2, "{r2}");

        let expected_2 = crate::compare::words_text(
            &WithdrawTo {
                chain_id: w.b.cfg.deployment.chain_id,
                vault: w.b.cfg.deployment.vault,
                recipient,
                fee_choice: 2,
            }
            .digest(),
        );
        let sbs2 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
        let rec0_after = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_b0)).unwrap().clone();
        let rec1_after = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_b1)).unwrap().clone();

        // Index 0 (was fee_choice: null) gets BOTH words_text AND fee_choice: 2 filled in.
        assert_eq!(rec0_after["fee_choice"], 2, "words repair must fill null fee_choice: {rec0_after}");
        assert_eq!(rec0_after["words_text"], expected_2, "{rec0_after}");
        assert!(rec0_after["words_note"].is_null(), "{rec0_after}");
        let mut r0_before_s = rec0_before.clone();
        let mut r0_after_s = rec0_after.clone();
        for k in ["words_text", "words_note", "fee_choice"] {
            r0_before_s.as_object_mut().unwrap().remove(k);
            r0_after_s.as_object_mut().unwrap().remove(k);
        }
        assert_eq!(r0_after_s, r0_before_s, "only words_text, words_note, and null fee_choice may change");

        // Index 1 (already had non-null fee_choice: 1) gets words_text filled in, keeping fee_choice: 1.
        assert_eq!(rec1_after["fee_choice"], 1, "repair must not overwrite a non-null fee_choice: {rec1_after}");
        assert_eq!(rec1_after["words_text"], expected_2, "{rec1_after}");
        assert!(rec1_after["words_note"].is_null(), "{rec1_after}");
    }
}

// ── Round 51: follow-ups from the round 50 review ───────────────────────────

#[test]
fn r51_words_repair_syncs_fee_from_only_when_fee_choice_is_null() {
    let recipient = [0xb1u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_old = 15_000_000_000_000u128;
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;

    let mut w = recover_world("r51-fee-from-sync-and-numeric-guard", true);
    let (_, e_old, _, leaf_old) = r40_derive(&w, &w.pub_written, &recipient, fee_old, 0);
    let (_, e_b_num, nf_b_num, leaf_b_num) = r40_derive(&w, &w.pub_written, &recipient, fee_b, 0);
    let (_, e_old_num, nf_old_num, leaf_old_num) = r40_derive(&w, &w.pub_written, &recipient, fee_old, 1);

    // Run 1: partial mode where E1 [[old, b]] is the latest event returned.
    // fee_old (index 0) is recovered as fee_choice: null, fee_from: null (treated as latest event).
    // Meanwhile, pre-seed two recovered records with numeric fee_choice values AND contrasting fee_from
    // values so we verify repair never touches either fee_choice or fee_from when fee_choice is a number:
    //   - e_b_num: fee_choice: 1, fee_from: "earlier menu" (confirmed current-menu spec has Some(2), None)
    //   - e_old_num: fee_choice: 4, fee_from: null (confirmed earlier-menu spec has None, Some("earlier menu"))
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "partial": true,
            "vault": null,
            "problems": ["Ethereum vault: timed out"],
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [],
                    "relay_fee_menu_read": false,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_old, fee_b]], BASE + 5));
        x.leaves.extend([leaf_old, leaf_b_num, leaf_old_num]);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_old, leaf_b_num, leaf_old_num], BASE + 50));
    }
    {
        let seeded = json!([
            {
                "id": "sb-r51-num-current",
                "created": 123456,
                "deployment": w.b.cfg.deployment.name,
                "account": w.pub_written,
                "symbol": "ETH",
                "decimals": 18,
                "eth_token": eth::addr_hex(&[0u8; 20]),
                "definition": w.b.cfg.deployment.tokens[0].definition,
                "denom_index": 0,
                "denom": DENOM.to_string(),
                "recipient": recipient_hex,
                "fee_choice": 1,
                "fee_from": "earlier menu",
                "max_relay_fee": fee_b.to_string(),
                "withdraw_fee": "0",
                "key_index": 0,
                "index_key": format!("sendback/{}/{}/{}/{}/{}", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient), fee_b),
                "exit_commitment": hex0x(&e_b_num),
                "release_nullifier": hex0x(&nf_b_num),
                "exit_leaf": hex0x(&leaf_b_num),
                "words_text": Value::Null,
                "words_note": names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD,
                "burn_block": Value::Null,
                "scanned_to": 0,
                "stage": "burned",
                "source": "recovered",
            },
            {
                "id": "sb-r51-num-earlier",
                "created": 123457,
                "deployment": w.b.cfg.deployment.name,
                "account": w.pub_written,
                "symbol": "ETH",
                "decimals": 18,
                "eth_token": eth::addr_hex(&[0u8; 20]),
                "definition": w.b.cfg.deployment.tokens[0].definition,
                "denom_index": 0,
                "denom": DENOM.to_string(),
                "recipient": recipient_hex,
                "fee_choice": 4,
                "fee_from": Value::Null,
                "max_relay_fee": fee_old.to_string(),
                "withdraw_fee": "0",
                "key_index": 1,
                "index_key": format!("sendback/{}/{}/{}/{}/{}", w.pub_written, eth::addr_hex(&[0u8; 20]), DENOM, eth::addr_hex(&recipient), fee_old),
                "exit_commitment": hex0x(&e_old_num),
                "release_nullifier": hex0x(&nf_old_num),
                "exit_leaf": hex0x(&leaf_old_num),
                "words_text": Value::Null,
                "words_note": names_mode::WORDS_NOTE_CURRENT_MENU_UNREAD,
                "burn_block": Value::Null,
                "scanned_to": 0,
                "stage": "burned",
                "source": "recovered",
            }
        ]);
        let mut all = w.b.store().load().unwrap();
        all["send_backs"] = seeded;
        w.b.store().save(&all).unwrap();
    }

    let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r1["added"], 1, "{r1}");
    let sbs1 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    let rec_old1 = sbs1.iter().find(|r| r["exit_commitment"] == hex0x(&e_old)).unwrap();
    assert!(rec_old1["fee_choice"].is_null(), "{rec_old1}");
    assert!(rec_old1["fee_from"].is_null(), "partial mode latest-event fee starts with fee_from: null: {rec_old1}");
    assert!(rec_old1["words_text"].is_null(), "{rec_old1}");

    // Run 2: normal run where E2 [[a, b]] is current (so fee_b is confirmed current choice 2 and
    // fee_old is confirmed earlier-menu choice 1).
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [{
                    "value": DENOM.to_string(),
                    "relay_fee_menu": [
                        { "value": fee_a.to_string() },
                        { "value": fee_b.to_string() }
                    ],
                    "relay_fee_menu_read": true,
                    "withdraw_fee": "0"
                }]
            }]
        }),
    ));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 15));
    }

    let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r2["added"], 0, "{r2}");
    assert_eq!(r2["repaired"].as_array().unwrap().len(), 3, "{r2}");

    let expected_1 = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 1,
        }
        .digest(),
    );
    let expected_2 = crate::compare::words_text(
        &WithdrawTo {
            chain_id: w.b.cfg.deployment.chain_id,
            vault: w.b.cfg.deployment.vault,
            recipient,
            fee_choice: 2,
        }
        .digest(),
    );

    let sbs2 = w.b.store().load().unwrap()["send_backs"].as_array().cloned().unwrap();
    let rec_old2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_old)).unwrap();
    let rec_b_num2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_b_num)).unwrap();
    let rec_old_num2 = sbs2.iter().find(|r| r["exit_commitment"] == hex0x(&e_old_num)).unwrap();

    // Null fee_choice record whose fee moved off the current menu gets words_text + matching
    // earlier-menu pair (fee_choice: null, fee_from: "earlier menu").
    assert!(rec_old2["fee_choice"].is_null(), "{rec_old2}");
    assert_eq!(
        rec_old2["fee_from"], "earlier menu",
        "null fee_choice repair must sync fee_from to match freshly recovered earlier-menu record: {rec_old2}"
    );
    assert_eq!(rec_old2["words_text"], expected_1, "{rec_old2}");
    assert!(rec_old2["words_note"].is_null(), "{rec_old2}");

    // Numeric fee_choice records keep BOTH fee_choice AND fee_from untouched even when spec differs.
    assert_eq!(rec_b_num2["fee_choice"], 1, "numeric fee_choice must be kept: {rec_b_num2}");
    assert_eq!(rec_b_num2["fee_from"], "earlier menu", "fee_from beside numeric fee_choice must be kept: {rec_b_num2}");
    assert_eq!(rec_b_num2["words_text"], expected_2, "{rec_b_num2}");
    assert!(rec_b_num2["words_note"].is_null(), "{rec_b_num2}");

    assert_eq!(rec_old_num2["fee_choice"], 4, "numeric fee_choice must be kept: {rec_old_num2}");
    assert!(rec_old_num2["fee_from"].is_null(), "fee_from beside numeric fee_choice must be kept: {rec_old_num2}");
    assert_eq!(rec_old_num2["words_text"], expected_1, "{rec_old_num2}");
    assert!(rec_old_num2["words_note"].is_null(), "{rec_old_num2}");
}

#[test]
fn r51_words_note_refreshes_only_from_complete_history_read() {
    let recipient = [0xb2u8; 20];
    let recipient_hex = util::checksum_address(&recipient);
    let fee_a = 25_000_000_000_000u128;
    let fee_b = 50_000_000_000_000u128;
    let fee_m1 = 10_000_000_000_000u128;
    let fee_m2 = 20_000_000_000_000u128;
    let denom1 = DENOM * 10;

    let mut w = recover_world("r51-words-note-complete-history-only", true);
    let (_, e_a, _, leaf_a) = r40_derive(&w, &w.pub_written, &recipient, fee_a, 0);

    let set_reg_1denom = |w: &mut RecoverWorld| {
        w.b.registry_cache = Some((
            util::now_ms(),
            json!({
                "vault": { "exits_possible": true },
                "tokens": [{
                    "symbol": "ETH",
                    "denoms": [{
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [
                            { "value": fee_b.to_string() },
                            { "value": fee_a.to_string() }
                        ],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    }]
                }]
            }),
        ));
    };
    set_reg_1denom(&mut w);

    // Run 1: normal run with eth_getLogs failing -> stores words_text: null and HISTORY_UNREAD note.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.fail_logs_topic.insert(
            crate::vault::relay_fee_menu_set_topic(),
            "eth_getLogs temporary error".to_owned(),
        );
        x.leaves.push(leaf_a);
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
    }
    let r1 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r1["added"], 1, "{r1}");
    let rec1 = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec1["exit_commitment"], hex0x(&e_a));
    assert!(rec1["words_text"].is_null(), "{rec1}");
    assert_eq!(rec1["words_note"], names_mode::WORDS_NOTE_HISTORY_UNREAD, "{rec1}");

    // Run 2: normal run whose RPC history lags (only E1 [[a, b]] returned vs current [b, a]).
    // History is incomplete -> must NOT refresh stored HISTORY_UNREAD note to HISTORY_DISAGREES.
    {
        let mut x = w.eth.lock().unwrap();
        x.fail_logs_topic.clear();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
    }
    let r2 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r2["added"], 0, "{r2}");
    assert!(r2["repaired"].as_array().unwrap().is_empty(), "{r2}");
    let rec2 = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec2, rec1, "incomplete history run must leave stale words_note unchanged");

    // Run 3: normal run with complete history (E1 [[a, b]] + E2 [[b, a]], matching current [b, a]).
    // Must refresh the stale note to WORDS_NOTE_MOVED_POSITION and persist it without adding to repaired.
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_b, fee_a]], BASE + 15));
    }
    let r3 = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r3["added"], 0, "{r3}");
    assert!(r3["repaired"].as_array().unwrap().is_empty(), "{r3}");
    let rec3 = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert!(rec3["words_text"].is_null(), "{rec3}");
    assert_eq!(
        rec3["words_note"],
        names_mode::WORDS_NOTE_MOVED_POSITION,
        "complete history run must refresh stale words_note to moved position: {rec3}"
    );
    let mut rec1_stripped = rec1.clone();
    let mut rec3_stripped = rec3.clone();
    rec1_stripped.as_object_mut().unwrap().remove("words_note");
    rec3_stripped.as_object_mut().unwrap().remove("words_note");
    assert_eq!(rec3_stripped, rec1_stripped, "note-only refresh must change only words_note");

    // Run 4a: normal run where eth_getLogs fails again -> must leave MOVED_POSITION unchanged
    // (never flip back to HISTORY_UNREAD).
    {
        let mut x = w.eth.lock().unwrap();
        x.fail_logs_topic.insert(
            crate::vault::relay_fee_menu_set_topic(),
            "eth_getLogs down again".to_owned(),
        );
    }
    let r4a = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r4a["added"], 0, "{r4a}");
    assert!(r4a["repaired"].as_array().unwrap().is_empty(), "{r4a}");
    let rec4a = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec4a, rec3, "failed eth_getLogs run must leave stored moved-position note unchanged");

    // Run 4b: normal run where RPC lags (only E1 [[a, b]] returned vs current [b, a]) ->
    // must leave MOVED_POSITION unchanged (never flip to HISTORY_DISAGREES).
    {
        let mut x = w.eth.lock().unwrap();
        x.fail_logs_topic.clear();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b]], BASE + 5));
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
    }
    let r4b = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r4b["added"], 0, "{r4b}");
    assert!(r4b["repaired"].as_array().unwrap().is_empty(), "{r4b}");
    let rec4b = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec4b, rec3, "lagging history run must leave stored moved-position note unchanged");

    // Run 4c: normal run where RPC returns zero menu events while current menu is non-empty ->
    // must leave MOVED_POSITION unchanged (never flip to HISTORY_UNREAD).
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
    }
    let r4c = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r4c["added"], 0, "{r4c}");
    assert!(r4c["repaired"].as_array().unwrap().is_empty(), "{r4c}");
    let rec4c = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec4c, rec3, "empty-events incomplete run must leave stored moved-position note unchanged");

    // Run 4d: per-token completeness check with two denominations: denom 0 matches latest event
    // ([b, a]) while denom 1 disagrees (vault [m2] vs event [m1]). Even though denom 0's own row
    // matches, the token's history is incomplete, so denom 0's moved-position note must stay intact.
    w.b.registry_cache = Some((
        util::now_ms(),
        json!({
            "vault": { "exits_possible": true },
            "tokens": [{
                "symbol": "ETH",
                "denoms": [
                    {
                        "value": DENOM.to_string(),
                        "relay_fee_menu": [
                            { "value": fee_b.to_string() },
                            { "value": fee_a.to_string() }
                        ],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    },
                    {
                        "value": denom1.to_string(),
                        "relay_fee_menu": [{ "value": fee_m2.to_string() }],
                        "relay_fee_menu_read": true,
                        "withdraw_fee": "0"
                    }
                ]
            }]
        }),
    ));
    {
        let mut x = w.eth.lock().unwrap();
        x.logs.clear();
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_a, fee_b], &[fee_m1]], BASE + 5));
        x.logs.push(relay_fee_menu_log(&[0u8; 20], &[&[fee_b, fee_a], &[fee_m1]], BASE + 15));
        let all = x.leaves.clone();
        x.logs.push(update_log(0, &all, &[leaf_a], BASE + 50));
    }
    let r4d = ok(&w.b.recover_exits(w.pub_written.clone(), json!([recipient_hex]).to_string(), "20".into()));
    assert_eq!(r4d["added"], 0, "{r4d}");
    assert!(r4d["repaired"].as_array().unwrap().is_empty(), "{r4d}");
    let rec4d = w.b.store().load().unwrap()["send_backs"][0].clone();
    assert_eq!(rec4d, rec3, "per-token incomplete history must leave stored moved-position note unchanged");
}

/// The payout service's interface, one example of everything: the service's and the proxy's tests read this same file.
const PAYOUT: &str = include_str!("../../../../web/deposit/test/vectors/payout-v1.json");
const EARLY: &str = "{\"claim_early\":true,\"confirm_weaker\":true}";

fn handed_over(name: &str) -> (World, String) {
    let (mut w, id) = recorded(name, true);
    w.b.test_receipt(&id);
    w.net.0.lock().unwrap().settle_status = json!({ "ok": true, "stage": "queued" });
    ok(&w.b.send_back_settle(id.clone(), EARLY.into()));
    (w, id)
}

#[test]
fn the_payout_example_file_is_what_this_app_sends_and_follows() {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
    let (w, _) = handed_over("payout-example");
    let sent = w.net.0.lock().unwrap().settled[0].clone();
    assert_eq!(keys(&sent), keys(&ex["settle_request"]));
    for k in ["vault", "receipt_hex", "journal_hex"] {
        for v in [&sent[k], &ex["settle_request"][k]] {
            let v = v.as_str().unwrap();
            assert!(v.trim_start_matches("0x").bytes().all(|b| b.is_ascii_hexdigit()), "{k} is hex");
        }
    }
    assert_eq!(util::hex_bytes(sent["journal_hex"].as_str().unwrap()).unwrap().len() as u64, ex["limits"]["journal_bytes"].as_u64().unwrap());
    // The journal's eight values, in the service's order.
    let j = &ex["journal_fields"];
    let (h, a) = (|k: &str| util::hex32(j[k].as_str().unwrap()).unwrap(), |k: &str| util::eth_address(j[k].as_str().unwrap()).unwrap());
    let n = |k: &str| j[k].as_str().unwrap().parse::<u128>().unwrap();
    let made = release_journal(&h("cfg_id"), &h("root"), &h("nullifier"), &a("token"), n("denom"), &a("recipient"), &a("relayer"), n("relay_fee"));
    assert_eq!(made, util::hex_bytes(ex["settle_request"]["journal_hex"].as_str().unwrap()).unwrap());
    // Every stage the service can answer.
    for (name, answer) in ex["status"].as_object().unwrap() {
        let (mut w, id) = handed_over(&format!("payout-example-{name}"));
        w.net.0.lock().unwrap().settle_status = answer.clone();
        if answer["stage"] == "released" {
            assert!(answer.as_object().unwrap().contains_key("tx"), "always there, maybe null: {name}");
            pay_on_ethereum(&w); // the service's word alone is never a payment
        }
        let s = ok(&w.b.send_back_status(id.clone()));
        assert_eq!((&s["settle"]["stage"], &s["settle"]["text"]), (&answer["stage"], &answer["text"]), "{name}: {s}");
        assert_eq!(s["stage"] == "released", answer["stage"] == "released", "{name}: {s}");
        if answer["stage"] == "failed" {
            assert_eq!(s["settle"]["error"], answer["error"], "{s}");
        }
    }
}

/// The release of the only send-back here lands on Ethereum (transaction 0x99…).
fn pay_on_ethereum(w: &World) {
    let nf = util::hex32(w.b.store().load().unwrap()["send_backs"][0]["release_nullifier"].as_str().unwrap()).unwrap();
    w.eth.lock().unwrap().spent_nullifiers.insert(nf);
}

#[test]
fn a_refusal_from_the_payout_example_file_is_told_by_its_code() {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    // Already paid: not "nothing was handed over"; the app looks at Ethereum for the release.
    let (mut w, id) = recorded("payout-example-paid", true);
    w.b.test_receipt(&id);
    w.net.0.lock().unwrap().settle_answer = ex["refusals"]["released"].clone();
    let r = w.b.send_back_settle(id, EARLY.into());
    assert!(!r.contains("Nothing was handed over"), "{r}");
    // A status the service can't answer right now is said, not dropped.
    let (mut w, id) = handed_over("payout-example-busy");
    w.net.0.lock().unwrap().settle_status = ex["refusals"]["busy"].clone();
    let s = ok(&w.b.send_back_status(id));
    assert!(s["settle_note"].is_string(), "{s}");
}

#[test]
fn every_refusal_of_a_proof_says_what_is_true_and_whether_to_try_again() {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    for (name, answer) in ex["refusals"].as_object().unwrap().iter().filter(|(n, _)| *n != "released") {
        let (mut w, id) = recorded(&format!("payout-no-{name}"), true);
        w.b.test_receipt(&id);
        w.net.0.lock().unwrap().settle_answer = answer.clone();
        let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), EARLY.into())).unwrap();
        let said = r["error"].as_str().unwrap();
        assert!(said.starts_with(answer["reason"].as_str().unwrap()) && said.contains("Nothing was handed over."), "{name}: {said}");
        assert_eq!(said.contains("Your proof is kept"), answer["retry"] == true || name == "rate_limited", "{name}: {said}");
        // Nothing is left behind that would block asking again.
        w.net.0.lock().unwrap().settle_answer = Value::Null;
        w.net.0.lock().unwrap().settle_status = ex["status"]["queued"].clone();
        assert_eq!(ok(&w.b.send_back_settle(id, EARLY.into()))["settle"]["stage"], "queued", "{name}");
    }
}

#[test]
fn a_payment_by_someone_else_is_looked_up_on_ethereum_and_is_not_said_before() {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    let by_other = "0x".to_owned() + &"99".repeat(32);
    // Seen by the service first, whether or not it names the transaction: not paid out until Ethereum shows it,
    // and then with the transaction Ethereum shows, not the service's.
    for name in ["released_by_someone_else_tx_not_found", "released_by_someone_else", "released"] {
        let (mut w, id) = handed_over(&format!("payout-late-{name}"));
        assert_eq!(ex["status"][name]["tx"].is_null(), name.ends_with("not_found"), "{name}");
        w.net.0.lock().unwrap().settle_status = ex["status"][name].clone();
        let s = ok(&w.b.send_back_status(id.clone()));
        assert!(s["stage"] != "released" && s["released_tx"].is_null() && s["settle_note"].as_str().unwrap().contains("looking for that payment"), "{name}: {s}");
        pay_on_ethereum(&w);
        let s = ok(&w.b.send_back_status(id));
        assert_eq!((s["stage"].as_str(), s["released_tx"].as_str(), s["settle_note"].is_null()), (Some("released"), Some(by_other.as_str()), true), "{name}: {s}");
    }
    // The service says so when the proof is handed over; this app's own look a moment before had not shown it.
    let (mut w, id) = recorded("payout-other-refused", true);
    w.b.test_receipt(&id);
    w.net.0.lock().unwrap().settle_answer = ex["refusals"]["released"].clone();
    let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), EARLY.into())).unwrap();
    assert!(r["error"].as_str().unwrap().contains("already paid this out"), "{r}");
    pay_on_ethereum(&w);
    let s = ok(&w.b.send_back_settle(id, EARLY.into()));
    assert_eq!((s["stage"].as_str(), s["released_tx"].as_str()), (Some("released"), Some(by_other.as_str())), "{s}");
    // As the answer to a question about its stage.
    let (mut w, id) = handed_over("payout-other-status");
    w.net.0.lock().unwrap().settle_status = ex["refusals"]["released"].clone();
    pay_on_ethereum(&w);
    let s = ok(&w.b.send_back_status(id));
    assert_eq!((s["stage"].as_str(), s["released_tx"].as_str(), s["settle_note"].is_null()), (Some("released"), Some(by_other.as_str()), true), "{s}");
}

#[test]
fn a_status_the_service_refuses_is_said_kept_and_asked_again() {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    let clock = crate::retry::clock::FakeClock::new(util::now_ms());
    let (mut w, id) = handed_over("payout-status-no");
    w.net.0.lock().unwrap().settle_status = ex["refusals"]["busy"].clone();
    for _ in 0..2 {
        let s = ok(&w.b.send_back_status(id.clone())); // the second one while it waits: the same words
        assert!(s["settle_note"].as_str().unwrap().contains(ex["refusals"]["busy"]["reason"].as_str().unwrap()), "{s}");
        assert_eq!((s["settle"]["stage"].as_str(), s["settle_id"].is_string()), (Some("queued"), true), "still handed over: {s}");
    }
    clock.advance_s(30);
    w.net.0.lock().unwrap().settle_status = ex["status"]["wrapping"].clone();
    let s = ok(&w.b.send_back_status(id));
    assert_eq!((s["settle"]["stage"].as_str(), s["settle_note"].is_null()), (Some("wrapping"), true), "{s}");
}

/// The service must be this vault's, for this vault's release program; and it is named when it is the one that is busy.
#[test]
fn a_payout_service_for_another_bridge_gets_no_proof() {
    let good = payout_info(true, &IMAGE);
    let with = |k: &str, v: Value| { let mut i = good.clone(); i[k] = v; i };
    let other = "0x".to_owned() + &"12".repeat(20);
    for (name, info, says) in [
        ("vault", with("vaults", json!([other])), "another bridge"),
        ("no-vaults", with("vaults", Value::Null), "another bridge"),
        ("image", with("release_image", json!(hex0x(&[0x6c; 32]))), "another kind of proof"),
        ("no-image", with("release_image", Value::Null), "another kind of proof"),
        ("accepts", with("accepts", json!(["exit"])), "takes no proofs"),
    ] {
        let (mut w, id) = recorded(&format!("payout-misfit-{name}"), true);
        // Read afresh: `recorded` had asked already, and an answer is kept for a minute.
        w.b.cfg.settle_rpc = format!("https://{name}.example/");
        w.b.test_receipt(&id);
        w.net.0.lock().unwrap().settle_info = info;
        let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), EARLY.into())).unwrap();
        assert!(r["error"].as_str().unwrap().contains(says), "{name}: {r}");
        assert!(w.net.0.lock().unwrap().settled.is_empty(), "{name}");
        assert_eq!(ok(&w.b.send_back_status(id))["settle_offer"]["available"], false, "{name}");
    }
    let (mut w, id) = recorded("payout-named", true);
    w.b.test_receipt(&id);
    let busy = lez::http_status_problem("https://pay.example/", "bridge_settle", 503, Some(9), r#"{"error":{"message":"settlement busy; retry later"}}"#);
    let down = lez::http_status_problem("https://pay.example/", "bridge_settle", 502, None, r#"{"error":{"message":"settlement unavailable; nothing was sent"}}"#);
    for (p, says) in [(busy, "The payout service is busy right now. Nothing was handed over; try again in 9 s."), (down, "The payout service is not answering right now. Nothing was handed over; try again in a minute.")] {
        w.net.0.lock().unwrap().fail_next.insert("bridge_settle".into(), VecDeque::from([Some(p)]));
        let r: Value = serde_json::from_str(&w.b.send_back_settle(id.clone(), EARLY.into())).unwrap();
        assert_eq!(r["error"], says);
    }
}

#[test]
fn a_proof_of_the_wrong_size_is_not_sent() {
    let ex: Value = serde_json::from_str(PAYOUT).unwrap();
    assert_eq!((json!(RECEIPT_BYTES.start()), json!(RECEIPT_BYTES.end())), (ex["limits"]["receipt_bytes_min"].clone(), ex["limits"]["receipt_bytes_max"].clone()));
    for (size, goes, says) in [(1_000usize, false, "not complete"), (1_001, true, ""), (348_160, true, ""), (348_161, false, "larger")] {
        let (mut w, id) = recorded(&format!("payout-size-{size}"), true);
        w.b.test_receipt(&id);
        let file = w.b.data.join("send-back").join(&id).join("receipt.bin");
        std::fs::write(&file, vec![7u8; size]).unwrap();
        w.net.0.lock().unwrap().settle_status = ex["status"]["queued"].clone();
        let r = w.b.send_back_settle(id, EARLY.into());
        assert_eq!(w.net.0.lock().unwrap().settled.len(), usize::from(goes), "{size}: {r}");
        assert!(r.contains(says), "{size}: {r}");
        assert_eq!(file.exists(), size > 1_000, "only a cut-off proof is thrown away, to be made again");
    }
}

// ── Remove on the Names app's card (remove.rs), its address book and its fee choice ──

fn rm(w: &mut World, id: &str) -> Value {
    ok(&w.b.send_back_remove(id.to_owned()))
}

fn code_of(v: &Value) -> (bool, &str) {
    (v["removed"] == true, v["code"].as_str().unwrap_or(""))
}

/// The stand-in bridges are all closed now; these tests need one in use.
fn open_world(name: &str, deployment: &str) -> World {
    let mut w = world(name, deployment);
    w.b.cfg.deployment.closed.clear();
    w
}

fn code_with_fee(w: &World, fee_choice: u8) -> String {
    let d = w.b.deployment();
    WithdrawTo { chain_id: d.chain_id, vault: d.vault, recipient: w.recipient, fee_choice }.encode()
}

fn planned(w: &mut World) -> String {
    let plan = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!(plan["stage"], "planned", "{plan}");
    plan["id"].as_str().unwrap().to_owned()
}

/// Request states the stand-in wallet answers `request_status` with (default: pending).
fn request_states() -> std::rc::Rc<std::cell::RefCell<HashMap<String, Value>>> {
    let map = std::rc::Rc::new(std::cell::RefCell::new(HashMap::<String, Value>::new()));
    let m = map.clone();
    stand_in::handle("request_status", move |args| {
        let v = m.borrow().get(args[0].as_str().unwrap_or_default()).cloned().unwrap_or(json!({ "state": "pending" }));
        json!({ "success": true, "value": v, "error": null })
    });
    map
}

#[test]
fn a_send_back_never_proposed_is_removed_after_the_chain_is_read_and_its_exit_index_is_never_reused() {
    let mut w = open_world("rm-planned", "bridge-test-network-v4");
    let id = planned(&mut w);
    w.net.0.lock().unwrap().tip = 150;
    let asked_before = stand_in::asked().len();
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (true, "never_burned"), "{v}");
    let c = &v["checked"];
    assert_eq!((c["burn_found"].as_bool(), c["released"].as_bool(), c["lez_tip"].as_u64(), c["wallet_job_state"].as_str()), (Some(false), Some(false), Some(150), Some("none")), "{v}");
    assert_eq!(c["deployment"], "bridge-test-network-v4");
    assert_eq!(stand_in::asked().len(), asked_before, "nothing was with the wallet: it is asked nothing");
    assert!(w.net.0.lock().unwrap().asked.iter().any(|m| m == "getBlockRange"), "the blocks since the last read were read");
    // Gone from the list; kept as a tombstone with what follows the exit again.
    assert!(ok(&w.b.send_backs())["send_backs"].as_array().unwrap().is_empty());
    let all = w.b.store().load().unwrap();
    let t = &all["removed_send_backs"][0];
    assert_eq!((t["id"].as_str(), t["removed_code"].as_str(), t["key_index"].as_u64(), t["scanned_to"].as_u64()), (Some(id.as_str()), Some("never_burned"), Some(0), Some(150)), "{t}");
    for k in ["account", "deployment", "token", "denom_index", "exit_commitment", "nf_r", "recipient", "removed_at"] {
        assert!(!t[k].is_null(), "{k}: {t}");
    }
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "not_found"));
    // The next plan to the same address takes the next exit index: never the same exit twice.
    let cfg = util::hex32(&w.b.cfg.deployment.cfg_id).unwrap();
    let again = ok(&w.b.send_back_plan("ETH".into(), "0".into(), format!("Public/{}", w.acct), w.code.clone()));
    assert_eq!(again["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(1), &w.recipient, &[0; 20], DENOM, 0, &cfg)));
    assert_ne!(again["id"].as_str(), Some(id.as_str()));
}

#[test]
fn a_burn_found_on_the_chain_keeps_the_send_back_though_nothing_was_recorded_here_and_a_release_removes_it() {
    let mut w = open_world("rm-found", "bridge-test-network-v4");
    let id = planned(&mut w);
    let e = util::hex32(w.b.sb_get(&id).unwrap()["exit_commitment"].as_str().unwrap()).unwrap();
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 260;
        // Sent from another install: nothing here knows it.
        n.blocks.insert(240, [vec![9u8; 50], e.to_vec()].concat());
    }
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "in_flight"), "{v}");
    assert_eq!(v["checked"]["burn_found"], true);
    let r = w.b.sb_get(&id).unwrap();
    assert_eq!((r["stage"].as_str(), r["burn_block"].as_u64()), (Some("checking"), Some(240)), "what the scan found is kept");
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "in_flight"));
    // Released on Ethereum (a fresh read of its own vault): removed, whatever the stage.
    w.eth.lock().unwrap().spent = true;
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (true, "released"), "{v}");
    assert_eq!(v["checked"]["released"], true);
    assert!(w.b.sb_get(&id).is_err());
    assert_eq!(w.b.store().load().unwrap()["removed_send_backs"][0]["removed_code"], "released");
}

#[test]
fn a_send_back_handed_to_the_relay_or_sent_stays_and_an_unreadable_sepolia_is_a_wait() {
    let mut w = open_world("rm-sent", "bridge-test-network-v4");
    let id = planned(&mut w);
    // A hand-over to the relay that got no reply: kept as an attempt, so in flight.
    let mut r = w.b.sb_get(&id).unwrap();
    r["relay_attempt"] = json!(util::now_ms());
    w.b.sb_put(&r).unwrap();
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "in_flight"));
    r["relay_attempt"] = Value::Null;
    w.b.sb_put(&r).unwrap();
    // Handed over (the Names app signed it): the attempt and the transaction are recorded.
    ok(&w.b.send_back_submit(id.clone(), "0xabcd".into()));
    let r = w.b.sb_get(&id).unwrap();
    assert!(r["burn_tx"].is_string(), "{r}");
    let v = rm(&mut w, &id);
    assert_eq!((code_of(&v), v["checked"]["burn_found"].as_bool()), ((false, "in_flight"), Some(true)), "{v}");
    // Sepolia can't be read: whether it was released can't be told, so nothing is removed.
    w.eth.lock().unwrap().down = true;
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    assert!(v["text"].as_str().unwrap().contains("Sepolia"), "{v}");
    assert!(w.b.sb_get(&id).is_ok());
}

#[test]
fn a_burn_with_the_wallet_keeps_the_send_back_and_an_unanswered_ask_is_a_wait() {
    let mut w = open_world("rm-wallet", "bridge-test-network-v4");
    let id = planned(&mut w);
    // A private burn proposed to the wallet: its request and its wallet job.
    let mut r = w.b.sb_get(&id).unwrap();
    r["kind"] = json!("private");
    r["stage"] = json!("approve");
    r["request"] = json!("pc-1");
    r["wallet_job"] = json!("wr-1");
    w.b.sb_put(&r).unwrap();
    let mut st = w.b.wstate().unwrap();
    st["jobs"].as_array_mut().unwrap().push(json!({ "id": "wr-1", "kind": "send_back", "subject": id, "request": "pc-1", "started": 1, "finished": null,
                                                    "state": "running", "phase": "approve", "meta": { "send_back": id } }));
    w.b.put_wstate(&st).unwrap();
    let states = request_states();
    let v = rm(&mut w, &id);
    assert_eq!((code_of(&v), v["checked"]["wallet_job_state"].as_str()), ((false, "with_wallet"), Some("running")), "{v}");
    assert_eq!(stand_in::asked().iter().filter(|(m, a)| m == "request_status" && a[0] == "pc-1").count(), 1, "asked once");
    // The wallet doesn't answer, or is busy: a wait, nothing removed.
    stand_in::script("request_status", vec![json!(stand_in::NO_ANSWER)]);
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    stand_in::script("request_status", vec![stand_in::busy()]);
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    assert!(v["text"].as_str().unwrap().contains("busy"), "{v}");
    assert!(w.b.sb_get(&id).is_ok());
    // It failed after the wallet got as far as sending it: a burn may exist.
    states.borrow_mut().insert("pc-1".into(), json!({ "state": "failed", "phase": "submit", "error": "the sequencer didn't answer" }));
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "in_flight"));
    // Rejected in the Names app: nothing went out; the chain is read, then it is removed.
    states.borrow_mut().insert("pc-1".into(), json!({ "state": "rejected" }));
    let v = rm(&mut w, &id);
    assert_eq!((code_of(&v), v["checked"]["wallet_job_state"].as_str()), ((true, "never_burned"), Some("ended")), "{v}");

    // A proposal that got no answer may still be in the Names app: never removed, and nothing asked.
    let id = planned(&mut w);
    let mut r = w.b.sb_get(&id).unwrap();
    r["stage"] = json!("approve");
    r["request"] = json!("unanswered");
    w.b.sb_put(&r).unwrap();
    let before = stand_in::asked().len();
    let v = rm(&mut w, &id);
    assert_eq!((code_of(&v), v["checked"]["wallet_job_state"].as_str()), ((false, "with_wallet"), Some("unanswered")), "{v}");
    assert_eq!(stand_in::asked().len(), before);
    // A wallet job this computer no longer has a record of: it can't be told that it ended.
    r["request"] = Value::Null;
    r["wallet_job"] = json!("wr-gone");
    w.b.sb_put(&r).unwrap();
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "with_wallet"));
    // A public burn's request, signed in the wallet: in flight (this module hands it to the relay).
    r["wallet_job"] = Value::Null;
    r["request"] = json!("rq-9");
    w.b.sb_put(&r).unwrap();
    states.borrow_mut().insert("rq-9".into(), json!({ "state": "done", "transaction": "abcd" }));
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "in_flight"));
}

#[test]
fn an_unreadable_bridge_test_network_is_a_wait_never_a_removal() {
    let mut w = open_world("rm-lez", "bridge-test-network-v4");
    let id = planned(&mut w);
    // The tip can't be read (busy past a read's patience).
    w.net.0.lock().unwrap().throttle.insert("getLastBlockId".into(), 3);
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    // The blocks can't be read: what was read is kept, nothing removed; the next press goes on.
    {
        let mut n = w.net.0.lock().unwrap();
        n.tip = 350;
        n.throttle.insert("getBlockRange".into(), 3);
    }
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    assert!(w.b.sb_get(&id).is_ok());
    assert_eq!(code_of(&rm(&mut w, &id)), (true, "never_burned"));

    // A tip below what was read (a reset network, or an endpoint behind): nothing removed.
    let id = planned(&mut w);
    let mut r = w.b.sb_get(&id).unwrap();
    r["scanned_to"] = json!(900);
    w.b.sb_put(&r).unwrap();
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    assert!(v["text"].as_str().unwrap().contains("reset"), "{v}");
    // More blocks than one call reads: read in parts, removed once the tip is reached.
    r["scanned_to"] = json!(350);
    w.b.sb_put(&r).unwrap();
    w.net.0.lock().unwrap().tip = 350 + crate::remove::SCAN_MAX + 500;
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unreachable"), "{v}");
    assert_eq!(w.b.sb_get(&id).unwrap()["scanned_to"].as_u64(), Some(350 + crate::remove::SCAN_MAX));
    assert_eq!(code_of(&rm(&mut w, &id)), (true, "never_burned"));
    // No deployment kept with it: not read on the current one; it stays.
    let id = planned(&mut w);
    let mut r = w.b.sb_get(&id).unwrap();
    r["deployment"] = json!("");
    w.b.sb_put(&r).unwrap();
    assert_eq!(code_of(&rm(&mut w, &id)), (false, "unknown"));
}

/// EIP-55's own examples (mixed case).
const A1: &str = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";
const A2: &str = "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359";
const A3: &str = "0xdbF03B407c01E7cD3CBea99509d93f8DDDC8C6FB";
const A4: &str = "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb";

/// An address of digits only (its EIP-55 form is itself).
fn digits(i: u64) -> String {
    format!("0x{i:040}")
}

fn refused(v: &Value) -> &str {
    assert_eq!(v["ok"], false, "{v}");
    v["error"]["code"].as_str().unwrap()
}

#[test]
fn the_address_book_saves_renames_and_refuses_as_the_contract_says() {
    let mut w = open_world("book", "bridge-test-network-v4");
    let c: Value = serde_json::from_str(&w.b.config()).unwrap();
    for f in ["address_book", "receive_remove", "send_back_remove"] {
        assert!(c["value"]["features"].as_array().unwrap().iter().any(|x| x == f), "{f}");
    }
    let s = ok(&w.b.address_book_save(A1.into(), "  main ".into()));
    assert_eq!(s["ok"], true, "{s}");
    let e = &s["entry"];
    assert_eq!((e["address"].as_str(), e["nickname"].as_str(), e["saved"].as_bool(), e["short"].as_str()), (Some(A1), Some("main"), Some(true), Some("0x5aAe…eAed")), "{e}");
    assert!(e["saved_at"].is_u64() && e["last_used"].is_null(), "{e}");
    // The words are send_back_check's for that address on this bridge.
    let check = ok(&w.b.send_back_check(A1.into()));
    assert_eq!((&e["words"], &e["words_text"]), (&check["words"], &check["words_text"]));
    let l = ok(&w.b.address_book_list());
    assert_eq!((l["deployment"].as_str(), l["max"].as_u64(), l["addresses"].as_array().unwrap().len()), (Some("bridge-test-network-v4"), Some(50), 1), "{l}");
    use std::os::unix::fs::PermissionsExt;
    let path = w.b.data.join("address_book.json");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!std::fs::read_to_string(&path).unwrap().contains("words"), "the words are never stored");
    // Saved again: renamed, the same entry.
    let saved_at = e["saved_at"].clone();
    let s = ok(&w.b.address_book_save(A1.into(), "Ledger".into()));
    assert_eq!((s["entry"]["nickname"].as_str(), &s["entry"]["saved_at"]), (Some("Ledger"), &saved_at));
    assert_eq!(s["addresses"].as_array().unwrap().len(), 1);
    // One address per nickname, case aside; its own name in another case is fine.
    assert_eq!(refused(&ok(&w.b.address_book_save(A2.into(), "LEDGER".into()))), "nickname_taken");
    assert_eq!(ok(&w.b.address_book_save(A1.into(), "LEDGER".into()))["entry"]["nickname"], "LEDGER");
    // Every address rule of the address route, and the nickname's.
    let lower = A2.to_ascii_lowercase();
    let flipped = format!("{}D", &A1[..A1.len() - 1]);
    let v4_vault = util::checksum_address(&w.b.deployment().vault);
    let v5_vault = util::checksum_address(&config::builtin("bridge-test-network-v5").unwrap().vault);
    for (address, code) in [
        (lower.as_str(), "bad_address:no_checksum"),
        (flipped.as_str(), "bad_address:bad_checksum"),
        ("0x1234", "bad_address:address"),
        ("not an address", "bad_address:address"),
        ("0x0000000000000000000000000000000000000000", "bad_address:recipient"),
        (v4_vault.as_str(), "bad_address:recipient"),
        (v5_vault.as_str(), "bad_address:recipient"),
    ] {
        assert_eq!(refused(&ok(&w.b.address_book_save(address.into(), "x".into()))), code, "{address}");
    }
    let long = "n".repeat(25);
    for name in ["", "   ", "main!", "café", long.as_str()] {
        assert_eq!(refused(&ok(&w.b.address_book_save(A2.into(), name.into()))), "bad_nickname", "{name:?}");
    }
    assert_eq!(ok(&w.b.address_book_list())["addresses"].as_array().unwrap().len(), 1, "a refusal changes nothing");
    // At most 50 saved: the 51st is refused, a rename still works.
    for i in 1..50u64 {
        assert_eq!(ok(&w.b.address_book_save(digits(i), format!("n{i}")))["ok"], true);
    }
    assert_eq!(ok(&w.b.address_book_list())["addresses"].as_array().unwrap().len(), 50);
    assert_eq!(refused(&ok(&w.b.address_book_save(A2.into(), "one more".into()))), "full");
    assert_eq!(ok(&w.b.address_book_save(digits(7), "seven".into()))["ok"], true);
}

#[test]
fn the_list_merges_the_addresses_sent_to_before_follows_the_bridge_and_remove_forgets_everywhere() {
    let mut w = open_world("book-merge", "bridge-test-network-v4");
    let chain = w.b.deployment().chain_id;
    let acct = format!("Public/{}", w.acct);
    // Sent to before (milliseconds there), by two accounts; one on another chain.
    util::write_private(&w.b.data.join("bridges.json"), json!({ "recipients": [
        { "account": acct, "chain_id": chain, "address": A1, "last_used": 1_795_000_000_000u64 },
        { "account": "Public/another", "chain_id": chain, "address": A2, "last_used": 1_796_000_000_000u64 },
        { "account": acct, "chain_id": 1, "address": A4, "last_used": 1_797_000_000_000u64 },
    ] }).to_string().as_bytes()).unwrap();
    ok(&w.b.address_book_save(A3.into(), "cold".into()));
    ok(&w.b.address_book_save(A1.into(), "main".into()));
    let l = ok(&w.b.address_book_list());
    let rows = l["addresses"].as_array().unwrap();
    let order: Vec<&str> = rows.iter().map(|r| r["address"].as_str().unwrap()).collect();
    assert_eq!(order, [A2, A1, A3], "used newest first (seconds), then never used: {l}");
    assert_eq!((rows[0]["nickname"].as_str(), rows[0]["saved"].as_bool(), rows[0]["last_used"].as_u64()), (Some(""), Some(false), Some(1_796_000_000)));
    assert_eq!((rows[1]["nickname"].as_str(), rows[1]["last_used"].as_u64()), (Some("main"), Some(1_795_000_000)));
    assert!(rows[2]["last_used"].is_null());
    // The words follow the bridge new send-backs use: v4's, then v5's, each send_back_check's.
    let v4_words = rows[2]["words_text"].clone();
    assert_eq!(v4_words, ok(&w.b.send_back_check(A3.into()))["words_text"]);
    ok(&w.b.bridge_use("bridge-test-network-v5".into()));
    let l5 = ok(&w.b.address_book_list());
    let r5 = l5["addresses"].as_array().unwrap().iter().find(|r| r["address"] == A3).unwrap().clone();
    assert_eq!(l5["deployment"], "bridge-test-network-v5");
    assert_ne!(r5["words_text"], v4_words);
    assert_eq!(r5["words_text"], ok(&w.b.send_back_check(A3.into()))["words_text"]);
    // A send-back to a saved address moves its own "last used" (the sent-to list keeps only 20).
    let before = util::now_ms() / 1000;
    w.b.remember_recipient(&acct, w.b.deployment().chain_id, &util::eth_address(A3).unwrap()).unwrap();
    let book: Value = serde_json::from_str(&std::fs::read_to_string(w.b.data.join("address_book.json")).unwrap()).unwrap();
    let kept = book["entries"].as_array().unwrap().iter().find(|e| e["address"] == A3).unwrap();
    assert!(kept["last_used"].as_u64().unwrap() >= before, "{kept}");
    // Remove drops the name and forgets the address for every account, so it isn't listed at all.
    let r = ok(&w.b.address_book_remove(A1.to_ascii_lowercase()));
    assert_eq!((r["ok"].as_bool(), r["removed"].as_bool()), (Some(true), Some(true)), "{r}");
    assert!(r["addresses"].as_array().unwrap().iter().all(|x| x["address"] != A1));
    assert!(ok(&w.b.send_back_recipients("".into()))["recipients"].as_array().unwrap().iter().all(|x| x["address"] != A1));
    assert_eq!(ok(&w.b.address_book_remove(A1.into()))["removed"], false, "not there: not an error");
    // An address only sent to before is removed the same way.
    assert_eq!(ok(&w.b.address_book_remove(A2.into()))["removed"], true);
    assert!(ok(&w.b.address_book_list())["addresses"].as_array().unwrap().iter().all(|x| x["address"] != A2));
    assert_eq!(refused(&ok(&w.b.address_book_remove("0x12".into()))), "bad_address:address");
}

/// docs/privacy-m5/release-fee.md: the Bridge to Ethereum step can cap a release-relay fee inside the
/// exit, from the vault's menu for that amount; the default stays 0 (finish it yourself, or the
/// settlement service), and a choice past the menu is refused before anything is derived.
#[test]
fn the_bridge_to_ethereum_step_caps_a_release_relay_fee_inside_the_exit() {
    const FEE: u128 = 50_000_000_000_000; // world(): the v4 registry's relay-fee menu for DENOM
    let mut w = open_world("feechoice", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let menu = ok(&w.b.send_back_fee_menu("ETH".into(), "0".into()));
    let choices = menu["choices"].as_array().unwrap();
    assert_eq!(choices.len(), 2, "{menu}");
    assert_eq!((choices[0]["choice"].as_u64(), choices[0]["fee"].as_str(), choices[0]["default"].as_bool()), (Some(0), Some("0"), Some(true)));
    assert_eq!((choices[1]["choice"].as_u64(), choices[1]["fee"].as_str(), choices[1]["default"].as_bool()), (Some(1), Some(FEE.to_string().as_str()), Some(false)));
    assert!(menu["who"].as_str().unwrap().contains("release relayer"), "{menu}");
    let words = menu.to_string().to_lowercase();
    assert!(!words.contains("official") && !words.contains("lookup"));

    let d = w.b.cfg.deployment.clone();
    let cfg = util::hex32(&d.cfg_id).unwrap();
    // No option: the code's choice (0), as before.
    let plain = ok(&w.b.send_back_plan("ETH".into(), "0".into(), acct.clone(), w.code.clone()));
    assert_eq!(plain["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(0), &w.recipient, &[0; 20], DENOM, 0, &cfg)));
    assert_eq!(plain["relay_fee_text"], format!("{} ETH", util::format_amount(0, 18)));
    // A pasted address fixes no fee: the wallet chooses. Choice 1 (as a number or a string): the
    // menu's value is the cap inside the exit.
    let addr = util::checksum_address(&w.recipient);
    let capped = ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), addr.clone(), r#"{"relay_fee_choice": 1}"#.into()));
    assert_eq!(capped["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(0), &w.recipient, &[0; 20], DENOM, FEE, &cfg)), "{capped}");
    assert_eq!(capped["relay_fee_text"], format!("{} ETH", util::format_amount(FEE, 18)));
    let again = ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), addr.clone(), r#"{"relay_fee_choice": "1"}"#.into()));
    assert_eq!(again["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(1), &w.recipient, &[0; 20], DENOM, FEE, &cfg)), "the next index of that context");
    // Choice 0 given by the wallet: no fee.
    let zero = ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), addr.clone(), r#"{"relay_fee_choice": 0}"#.into()));
    assert_eq!(zero["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(1), &w.recipient, &[0; 20], DENOM, 0, &cfg)));
    // Past the menu, or not a number: refused.
    for bad in [r#"{"relay_fee_choice": 2}"#, r#"{"relay_fee_choice": 9}"#, r#"{"relay_fee_choice": "x"}"#, r#"{"relay_fee_choice": -1}"#] {
        let r: Value = serde_json::from_str(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), addr.clone(), bad.into())).unwrap();
        assert_eq!(r["success"], false, "{bad}: {r}");
    }
    let f: Value = serde_json::from_str(&w.b.config()).unwrap();
    assert!(f["value"]["features"].as_array().unwrap().iter().any(|x| x == "release_fee_choice"), "{f}");
}

#[test]
fn the_fee_menu_sheet_has_no_relay_fee_first_and_says_what_each_fee_is() {
    let row = json!({ "value": "1000000000000000000", "withdraw_fee": "0",
        "relay_fee_menu": [{ "value": "5000000000000000", "pct": "0.50%" }, { "value": "10000000000000000", "pct": "1.00%" }] });
    let v = crate::sendback::fee_menu_view("ETH", 18, &row);
    let c = v["choices"].as_array().unwrap();
    assert_eq!(c.len(), 3);
    assert_eq!(c[0]["title"], "No relay fee");
    assert_eq!(c[1]["fee"], "5000000000000000");
    assert!(c[1]["title"].as_str().unwrap().contains("0.50%"));
    assert!(c[2]["receive_text"].as_str().unwrap().starts_with("At least "));
    assert!(v["privacy"].as_str().unwrap().contains("most people"));
    assert_eq!(crate::sendback::fee_choice_option(&json!({})).unwrap(), None);
    assert_eq!(crate::sendback::fee_choice_option(&json!({ "relay_fee_choice": 4 })).unwrap(), Some(4));
    assert!(crate::sendback::fee_choice_option(&json!({ "relay_fee_choice": 5 })).is_err());
}

/// next-1119b, the conductor's decision: a withdraw-to code fixes its release-fee choice (the bridge
/// page's four words and the opening's on the Names Wallet's sheet are made with it), so the wallet
/// can't plan another one from it; a pasted address takes any choice. Nothing is stored on a refusal.
#[test]
fn a_code_s_fee_choice_is_the_only_one_its_send_back_can_take() {
    const FEE: u128 = 50_000_000_000_000; // world(): the v4 registry's relay-fee menu for DENOM
    let mut w = open_world("codefee", "bridge-test-network-v4");
    let acct = format!("Public/{}", w.acct);
    let cfg = util::hex32(&w.b.cfg.deployment.cfg_id).unwrap();
    // The code says 0 (the page's default), the wallet asks 1; the code says 1, the wallet asks 0.
    for (code, asked) in [(w.code.clone(), 1), (code_with_fee(&w, 1), 0)] {
        let opts = format!(r#"{{"relay_fee_choice": {asked}}}"#);
        let r: Value = serde_json::from_str(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), code, opts)).unwrap();
        assert_eq!(r["success"], false, "{r}");
        let e = r["error"].as_str().unwrap();
        assert!(e.starts_with(CODE_FEE_REFUSED) && e.contains(&format!("asked for {asked}")), "{e}");
    }
    assert_eq!(ok(&w.b.send_backs())["send_backs"].as_array().map_or(0, Vec::len), 0, "nothing planned");
    assert!(w.b.wstate().unwrap()["exit_next"].as_object().is_none_or(|m| m.is_empty()), "no exit index used");
    // The code's own choice, given or not: planned, with the code's words.
    let check = ok(&w.b.send_back_check(code_with_fee(&w, 1)));
    let one = ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), code_with_fee(&w, 1), r#"{"relay_fee_choice": 1}"#.into()));
    assert_eq!(one["exit_commitment"], hex0x(&wallet::exit_commitment(&value_at(0), &w.recipient, &[0; 20], DENOM, FEE, &cfg)), "{one}");
    assert_eq!(one["words_text"], check["words_text"], "the plan's words are the page's");
    ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), w.code.clone(), r#"{"relay_fee_choice": 0}"#.into()));
    ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), w.code.clone(), "{}".into()));
    // A pasted address: any choice on the menu.
    let addr = util::checksum_address(&w.recipient);
    let free = ok(&w.b.send_back_plan_with("ETH".into(), "0".into(), acct.clone(), addr, r#"{"relay_fee_choice": 1}"#.into()));
    assert_eq!(free["relay_fee_text"], format!("{} ETH", util::format_amount(FEE, 18)));
}

#[test]
fn a_send_back_on_a_closed_bridge_cannot_be_checked_and_stays() {
    let mut w = world("rm-closed", "bridge-test-network-v4");
    w.b.cfg.deployment.closed.clear();
    let id = planned(&mut w);
    w.b.cfg.deployment = config::builtin("sepolia-v9").unwrap();
    let before = w.eth.lock().unwrap().seen.len();
    let v = rm(&mut w, &id);
    assert_eq!(code_of(&v), (false, "unknown"), "{v}");
    assert!(v["text"].as_str().unwrap().contains("closed") && w.b.sb_get(&id).is_ok(), "{v}");
    let v4 = config::builtin("bridge-test-network-v4").unwrap();
    assert!(w.eth.lock().unwrap().seen[before..].iter().all(|a| *a == v4.vault), "read on its own vault, never the one in use");
    // Paid out on its own vault: it can go.
    w.eth.lock().unwrap().spent = true;
    assert_eq!(code_of(&rm(&mut w, &id)), (true, "released"));
}

/// The by-hand proof command is gone for good; the call stays so an older Names app hears why.
#[test]
fn the_by_hand_witness_call_never_gives_or_writes_the_secret() {
    let mut w = open_world("witness", "bridge-test-network-v4");
    let id = planned(&mut w);
    let asked = stand_in::asked().len();
    let r = w.b.send_back_witness(id.clone());
    let v: Value = serde_json::from_str(&r).unwrap();
    assert_eq!(v["success"], false, "{v}");
    assert!(v["error"].as_str().unwrap().starts_with(crate::sendback::NO_COMMAND), "{v}");
    assert_eq!(stand_in::asked().len(), asked, "the wallet is asked for no secret");
    let secret = to_hex(&value_at(0));
    assert!(!r.contains(&secret));
    let mut stack = vec![w.b.data.clone()];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(p).unwrap().flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                assert!(!String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()).contains(&secret), "{:?}", e.path());
                assert_ne!(e.file_name(), "k");
            }
        }
    }
    // A paid relayer: refused before anything is read; nothing is started or sent.
    for r in [w.b.send_back_prove_with(id.clone(), r#"{"relayer":"0x1111111111111111111111111111111111111111","relay_fee":"1"}"#.into()), w.b.release_relayer_hand(id.clone(), "https://example.test".into()), w.b.release_relayer_daemon("start".into(), "{}".into())] {
        let v: Value = serde_json::from_str(&r).unwrap();
        assert_eq!((v["success"].as_bool(), v["error"].as_str()), (Some(false), Some(crate::sendback::NO_RELAYER)), "{v}");
    }
    assert_eq!(ok(&w.b.release_relayer_info("https://example.test".into()))["available"], false);
    assert_eq!(stand_in::asked().len(), asked);
}
