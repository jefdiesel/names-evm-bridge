//! Tests of the gate reads, the node reader and the decoding, against the repo's recorded node answers
//! (`lez-bridge/l1sig/testdata`, `deploy/testdata`) and the eth_rpc_module's recorded replies.

use super::abi::{self, RunEntry};
use super::encode::{self, Post};
use super::gate::{self, Finality, Gate, GateRpc};
use super::http;
use super::node::{self, Collect, HttpL1, NodeGet, NodeInfo, L1};
use super::{hours, iso, parse_iso, Fail};
use l1sig_core::Era;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

pub(crate) fn read_json(rel: &str) -> Value {
    let p = repo().join(rel);
    let s = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&s).unwrap()
}

fn h32(b: u8) -> String {
    abi::hex(&[b; 32])
}

fn word(n: u64) -> String {
    format!("{n:064x}")
}

// ---- the copy of lez-bridge/l1sig ----

fn deps_table(toml: &str) -> String {
    let start = toml.find("\n[dependencies]\n").expect("a [dependencies] table") + 1;
    let rest = &toml[start..];
    let end = rest[1..].find("\n[").map_or(rest.len(), |i| i + 1);
    rest[..end].trim_end().to_string()
}

#[test]
fn l1sig_core_copy_is_the_repo_crate() {
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("l1sig_core");
    let there = repo().join("lez-bridge/l1sig");
    let a = std::fs::read(here.join("src/lib.rs")).unwrap();
    let b = std::fs::read(there.join("src/lib.rs")).unwrap();
    assert!(
        a == b,
        "rust-lib/l1sig_core/src/lib.rs differs from lez-bridge/l1sig/src/lib.rs: copy it again"
    );
    let ta = std::fs::read_to_string(here.join("Cargo.toml")).unwrap();
    let tb = std::fs::read_to_string(there.join("Cargo.toml")).unwrap();
    assert_eq!(
        deps_table(&ta),
        deps_table(&tb),
        "the copy's [dependencies] differ from lez-bridge/l1sig's"
    );
}

// ---- small helpers ----

#[test]
fn time_helpers_match_the_python() {
    assert_eq!(iso(1_797_811_200), "2026-12-21T00:00:00Z");
    assert_eq!(parse_iso("2026-12-21T00:00:00Z"), Some(1_797_811_200));
    assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_iso("rehearsal"), None);
    assert_eq!(parse_iso("2026-13-01T00:00:00Z"), None);
    assert_eq!(hours(4 * 3600), "4 h 0 min");
    assert_eq!(hours(40 * 3600 + 61), "40 h 1 min");
    assert_eq!(hours(-61), "-0 h 1 min");
}

// ---- ABI ----

fn pending_hex(p: &abi::Pending) -> String {
    [
        p.journal_digest.clone(),
        p.prev_state.clone(),
        p.new_state.clone(),
        p.anchor_msg_id.clone(),
        p.block_hash.clone(),
        word(p.epoch),
        word(p.block_id),
        word(p.accepted_at),
        word(p.signers),
        p.run_hash.clone(),
        p.committee.clone(),
        p.start_parent.clone(),
        p.new_era.clone(),
        word(p.era_change),
    ]
    .concat()
}

fn enc_bytes(b: &[u8]) -> String {
    let pad = (32 - b.len() % 32) % 32;
    format!("{}{}{}", word(b.len() as u64), abi::hex(b), "00".repeat(pad))
}

/// The Python tests' `submit_calldata`.
pub(crate) fn submit_calldata(journal: &[u8], seal: &[u8], run: &[RunEntry]) -> String {
    let (j, s) = (enc_bytes(journal), enc_bytes(seal));
    let head = 3 * 32;
    let (oj, os, orun) = (head, head + j.len() / 2, head + j.len() / 2 + s.len() / 2);
    let arr: String = std::iter::once(word(run.len() as u64))
        .chain(run.iter().map(|e| format!("{}{}", e.word, abi::bare(&e.msg))))
        .collect();
    format!(
        "0x{}{}{}{}{j}{s}{arr}",
        abi::SEL_SUBMIT,
        word(oj as u64),
        word(os as u64),
        word(orun as u64)
    )
}

fn sample_pending() -> abi::Pending {
    abi::Pending {
        journal_digest: h32(0xd1),
        prev_state: h32(1),
        new_state: h32(2),
        anchor_msg_id: h32(0xaa),
        block_hash: h32(0xbb),
        epoch: 3,
        block_id: 24750,
        accepted_at: 1_766_000_000,
        signers: 0b11101,
        run_hash: h32(0x33),
        committee: h32(0x44),
        start_parent: h32(0x55),
        new_era: h32(0x66),
        era_change: 0,
    }
}

#[test]
fn pending_keys_and_dispute_decode() {
    let p = sample_pending();
    assert_eq!(abi::decode_pending(&format!("0x{}", pending_hex(&p))).unwrap(), p);
    assert!(abi::decode_pending(&format!("0x{}", &pending_hex(&p)[64..])).is_err());
    let keys: Vec<String> = (1..=5u8).map(h32).collect();
    let arr = format!("0x{}{}{}", word(32), word(5), keys.concat());
    assert_eq!(abi::decode_bytes32_array(&arr).unwrap(), keys);
    // the Python slices: a count past the end gives what is there
    let short = format!("0x{}{}{}", word(32), word(9), keys.concat());
    assert_eq!(abi::decode_bytes32_array(&short).unwrap(), keys);
    assert!(abi::decode_bytes32_array("0x").is_err());
    let d = abi::decode_dispute(&format!(
        "0x{}{}{}{}",
        word(1_766_003_600),
        word(24750),
        h32(0xaa),
        word(4)
    ))
    .unwrap();
    assert_eq!(
        (d.at, d.block_id, d.kind, d.kind_name()),
        (1_766_003_600, 24750, 4, "a fork alarm".to_string())
    );
    assert!(abi::decode_dispute("0x").is_err());
}

#[test]
fn quantities_and_words_refuse_bad_data() {
    assert_eq!(abi::quantity("0xbd332d").unwrap(), 0xbd332d);
    assert_eq!(abi::quantity(&format!("0x{}", word(7))).unwrap(), 7);
    assert!(abi::quantity("0x").is_err());
    assert!(abi::quantity(&format!("0x1{}", "0".repeat(16))).is_err());
    assert!(abi::words("0x1234").is_err());
    assert_eq!(abi::words("0x").unwrap(), Vec::<String>::new());
    assert!(abi::words(&format!("0x{}", "zz".repeat(32))).is_err());
}

#[test]
fn submit_run_round_trip_and_run_hash() {
    let run = vec![
        RunEntry {
            word: word(abi::COUNTED | 1),
            msg: h32(0x11),
        },
        RunEntry {
            word: word(0xFFFF),
            msg: h32(0x22),
        },
    ];
    let data = submit_calldata(&[1u8; 333], &[2u8; 260], &run);
    assert_eq!(abi::decode_submit_run(&data).unwrap(), run);
    assert!(run[0].counted() && run[0].index() == 1 && !run[1].counted());
    let e = abi::decode_submit_run(&format!("0xdeadbeef{}", &data[10..])).unwrap_err();
    assert!(e.to_string().contains("not a submit call"), "{e}");
    // cut short: an error, not a panic
    assert!(abi::decode_submit_run(&data[..data.len() - 64]).is_err());
    assert!(abi::decode_submit_run(&data[..10 + 64]).is_err());
    // python3 -c 'hashlib.sha256(b"RFP022/l1sig/run/v1" + (0x10001).to_bytes(32) + b"\x11"*32 + (0xffff).to_bytes(32) + b"\x22"*32)'
    assert_eq!(
        abi::run_hash(&run).unwrap(),
        "9e4fbac4dff3a3c9e23b2ca864cf98d7496109da0af7248737e661192c9e6ff1"
    );
}

// ---- the eth_rpc_module envelope ----

#[test]
fn envelopes_as_the_eth_rpc_module_answers() {
    // the module's own replies, recorded 2026-12 (.job/ref/ethfix of the bridge app)
    let ok = r#"{"ok":true,"result":"0xbd332d","route":"direct"}"#;
    assert_eq!(gate::envelope("eth_blockNumber", ok).unwrap(), json!("0xbd332d"));
    let missing = r#"{"ok":true,"result":null,"route":"direct"}"#;
    assert_eq!(
        gate::envelope("eth_getTransactionByHash", missing).unwrap(),
        Value::Null
    );
    let revert = r#"{"code":"rpc","error":"rpc error 3: execution reverted","ok":false}"#;
    assert_eq!(
        gate::envelope("eth_call", revert).unwrap_err(),
        Fail::error("RpcError", "eth_call: rpc error 3: execution reverted")
    );
    let wide = r#"{"code":"rpc","error":"rpc error -32701: exceed maximum block range: 50000","ok":false}"#;
    assert!(gate::envelope("eth_getLogs", wide)
        .unwrap_err()
        .to_string()
        .contains("-32701"));
    let chain = r#"{"code":"unknown_chain","error":"no configuration for chain 424242","ok":false}"#;
    assert_eq!(
        gate::envelope("eth_call", chain).unwrap_err().to_string(),
        "RpcError: eth_call: no configuration for chain 424242 (unknown_chain)"
    );
    assert!(gate::envelope("eth_call", "not json").is_err());
    assert!(gate::envelope("eth_call", r#"{"result":"0x"}"#).is_err());
}

type Answer = Box<dyn Fn(&str, &Value) -> Result<String, String>>;

/// A gate stand-in at the raw_rpc level: answers by method (and eth_call by selector), records every call.
struct Rec {
    calls: RefCell<Vec<(String, Value)>>,
    answer: Answer,
}

impl Rec {
    fn new(answer: impl Fn(&str, &Value) -> Result<String, String> + 'static) -> Self {
        Self {
            calls: RefCell::new(Vec::new()),
            answer: Box::new(answer),
        }
    }

    fn methods(&self) -> Vec<String> {
        self.calls.borrow().iter().map(|c| c.0.clone()).collect()
    }
}

impl GateRpc for Rec {
    fn raw_rpc(&self, method: &str, params_json: &str, _timeout: Duration) -> Result<String, String> {
        let params: Value = serde_json::from_str(params_json).map_err(|e| e.to_string())?;
        self.calls.borrow_mut().push((method.to_string(), params.clone()));
        (self.answer)(method, &params)
    }
}

fn ok(v: Value) -> Result<String, String> {
    Ok(json!({"ok": true, "result": v}).to_string())
}

#[test]
fn a_refresh_moves_the_reads_to_a_new_final_block() {
    let stop = AtomicBool::new(false);
    let head = std::cell::Cell::new(0x895440u64);
    let rec = Rec::new(move |m, _p| match m {
        "eth_blockNumber" => {
            head.set(head.get() + 12);
            ok(json!(format!("{:#x}", head.get())))
        }
        "eth_call" => ok(json!(format!("0x{}", word(1)))),
        _ => panic!("{m}"),
    });
    let g = Gate::open(&rec, "9a", Finality::BelowLatest(64), Duration::ZERO, &stop).unwrap();
    assert_eq!(g.block(), 0x895440 + 12 - 64);
    g.refresh().unwrap();
    assert_eq!(g.block(), 0x895440 + 24 - 64);
    g.halted().unwrap();
    let calls = rec.calls.borrow().clone();
    assert_eq!(calls[2].1[1], json!(format!("{:#x}", 0x895440 + 24 - 64)));
}

#[test]
fn the_gate_reads_at_the_finality_block() {
    let stop = AtomicBool::new(false);
    let rec = Rec::new(|m, p| match m {
        "eth_getBlockByNumber" => {
            assert_eq!(p[0], json!("finalized"));
            ok(json!({"number": "0x895440"}))
        }
        "eth_blockNumber" => ok(json!("0x895440")),
        "eth_call" => ok(json!(format!("0x{}", word(86_400)))),
        _ => panic!("{m}"),
    });
    let g = Gate::open(
        &rec,
        "0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a",
        Finality::Finalized,
        Duration::ZERO,
        &stop,
    )
    .unwrap();
    assert_eq!(g.block(), 0x895440);
    assert_eq!(g.contest_window().unwrap(), 86_400);
    let calls = rec.calls.borrow().clone();
    assert_eq!(
        calls[1].1[1],
        json!("0x895440"),
        "eth_call at the final block, not latest"
    );
    assert_eq!(calls[1].1[0]["data"], json!(format!("0x{}", abi::SEL_CONTEST_WINDOW)));
    assert_eq!(calls[1].1[0]["to"], json!("0x9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a"));
    let g = Gate::open(&rec, "9a", Finality::BelowLatest(64), Duration::ZERO, &stop).unwrap();
    assert_eq!(g.block(), 0x895440 - 64);
    // a revert is an error, never a zero
    let rev = Rec::new(|m, _| match m {
        "eth_blockNumber" => ok(json!("0x10")),
        _ => Ok(r#"{"code":"rpc","error":"rpc error 3: execution reverted","ok":false}"#.to_string()),
    });
    let g = Gate::open(&rev, "9a", Finality::BelowLatest(0), Duration::ZERO, &stop).unwrap();
    assert!(g.halted().unwrap_err().to_string().contains("execution reverted"));
    // a module call that fails
    let down = Rec::new(|_, _| Err("PluginCallFailed: timed out".to_string()));
    let e = Gate::open(&down, "9a", Finality::Finalized, Duration::ZERO, &stop)
        .err()
        .unwrap();
    assert!(e.to_string().contains("eth_rpc_module: PluginCallFailed"), "{e}");
}

#[test]
fn the_submit_is_searched_back_in_spans_of_1000() {
    let stop = AtomicBool::new(false);
    let digest = h32(0xd1);
    let d2 = digest.clone();
    let rec = Rec::new(move |m, p| match m {
        "eth_blockNumber" => ok(json!(format!("{:#x}", 9_000_000))),
        "eth_getLogs" => {
            let lo = abi::quantity(p[0]["fromBlock"].as_str().unwrap()).unwrap();
            let hi = abi::quantity(p[0]["toBlock"].as_str().unwrap()).unwrap();
            assert!(hi - lo < 1000);
            if lo <= 8_998_500 && 8_998_500 <= hi {
                ok(
                    json!([{"data": format!("0x{d2}{}", "00".repeat(160)), "transactionHash": format!("0x{}", h32(0x7e))}]),
                )
            } else {
                ok(json!([]))
            }
        }
        _ => panic!("{m}"),
    });
    let g = Gate::open(&rec, "9a", Finality::BelowLatest(0), Duration::ZERO, &stop).unwrap();
    assert_eq!(g.find_submit(&digest, 9000).unwrap(), format!("0x{}", h32(0x7e)));
    assert_eq!(rec.methods(), ["eth_blockNumber", "eth_getLogs", "eth_getLogs"]);
    let e = g.find_submit(&h32(0xee), 2500).unwrap_err();
    assert!(
        e.to_string().contains("no UpdateAccepted with journal digest 0xeeee"),
        "{e}"
    );
    assert_eq!(rec.methods().iter().filter(|m| *m == "eth_getLogs").count(), 2 + 3);
    // the window refused as too wide by the endpoint: an error with its text
    let wide = Rec::new(|m, _| match m {
        "eth_blockNumber" => ok(json!("0x100000")),
        _ => Ok(
            r#"{"code":"rpc","error":"rpc error -32701: exceed maximum block range: 50000","ok":false}"#.to_string(),
        ),
    });
    let g = Gate::open(&wide, "9a", Finality::BelowLatest(0), Duration::ZERO, &stop).unwrap();
    assert!(g
        .find_submit(&digest, 9000)
        .unwrap_err()
        .to_string()
        .contains("exceed maximum block range"));
}

#[test]
fn a_stop_ends_the_gate_reads() {
    let stop = AtomicBool::new(false);
    let rec = Rec::new(|_, _| ok(json!("0x10")));
    let g = Gate::open(&rec, "9a", Finality::BelowLatest(0), Duration::from_secs(30), &stop).unwrap();
    stop.store(true, Ordering::SeqCst);
    let t = Instant::now();
    assert_eq!(g.contest_window().unwrap_err(), Fail::Stopped);
    assert!(t.elapsed() < Duration::from_millis(200));
}

// ---- encoders and posts, against the recorded node answers ----

fn blocks(rel: &str) -> Vec<Value> {
    match read_json(rel) {
        Value::Array(a) => a,
        v => vec![v],
    }
}

fn keys_of(channel_json: &Value) -> Vec<String> {
    channel_json["accredited_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k.as_str().unwrap().to_string())
        .collect()
}

fn era_0404() -> Era {
    let w = read_json("lez-bridge/l1sig/testdata/node-answers-0404/chain-fork.json")["fork_digest"]
        .as_str()
        .unwrap()
        .to_string();
    encode::era_of(&w).unwrap()
}

fn same(got: &Post, want: &Value, fields: &[&str]) {
    let g = serde_json::to_value(got).unwrap();
    for f in fields {
        assert_eq!(g[*f], want[*f], "LEZ {:?} field {f}", got.lez_block_id);
    }
}

#[test]
fn the_0101_posts_are_collected_as_l1sig_fetch_collects_them() {
    let dir = "lez-bridge/l1sig/testdata/node-answers";
    let ch = h32(1);
    let mut all = Vec::new();
    let (p, c) = encode::extract(
        &blocks(&format!("{dir}/blocks-slot_from=3440000&slot_to=3457999.json")),
        &ch,
        &Era::V034,
        true,
    )
    .unwrap();
    all.extend(p);
    assert!(c.is_empty());
    let mut names: Vec<String> = std::fs::read_dir(repo().join(dir))
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("block-"))
        .collect();
    names.sort();
    for n in &names {
        let (p, _) = encode::extract(&blocks(&format!("{dir}/{n}")), &ch, &Era::V034, false).unwrap();
        all.extend(p);
    }
    let keys = keys_of(&read_json(&format!("{dir}/channel.json")));
    let posts = encode::finish_posts(all, &keys);
    let want = read_json("lez-bridge/l1sig/testdata/testnet-0101-posts.json");
    let ids: Vec<_> = posts.iter().map(|p| p.lez_block_id.unwrap()).collect();
    assert_eq!(ids, [83003, 83047, 83048, 83049, 83050, 83051, 83052]);
    for (g, w) in posts.iter().zip(want["posts"].as_array().unwrap()) {
        same(
            g,
            w,
            &[
                "tx",
                "tx_hash",
                "signature",
                "signer",
                "parent",
                "msg_id",
                "lez_block_hash",
                "signer_index",
                "l1_slot",
            ],
        );
    }
}

const FIELDS_0404: &[&str] = &[
    "lez_block_id",
    "lez_prev_hash",
    "lez_block_hash",
    "lez_hash_ok",
    "lez_block_len",
    "l1_block_id",
    "l1_slot",
    "tx",
    "tx_hash",
    "signature",
    "signer",
    "parent",
    "msg_id",
    "signer_index",
];

#[test]
fn the_0404_posts_are_collected_under_the_fork_digest_and_refused_without() {
    let dir = "lez-bridge/l1sig/testdata/node-answers-0404";
    let file = format!("{dir}/blocks-slot_from=6225943&slot_to=6230942.json");
    // The public export (scripts/export-public.sh) holds this block answer back (its guard refuses the file: a chance
    // match inside a proof). In a copy without it the test skips, saying so; where it is, the test runs in full.
    if !repo().join(&file).exists() {
        eprintln!("skipped: not in this copy (the public export holds back {file})");
        return;
    }
    let b = blocks(&file);
    let ch = h32(4);
    let (posts, _) = encode::extract(&b, &ch, &era_0404(), true).unwrap();
    let keys = keys_of(&read_json(&format!("{dir}/channel.json")));
    let posts = encode::finish_posts(posts, &keys);
    let want = read_json("lez-bridge/l1sig/testdata/testnet-0404-posts.json");
    let want: Vec<&Value> = want["posts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| (6_225_943..=6_230_942).contains(&p["l1_slot"].as_u64().unwrap()))
        .collect();
    assert!(!want.is_empty());
    assert_eq!(posts.len(), want.len());
    for (g, w) in posts.iter().zip(&want) {
        same(g, w, FIELDS_0404);
    }
    let e = encode::extract(&b, &ch, &Era::V034, true).unwrap_err();
    assert!(e.contains("transaction hash differs from the node's"), "{e}");
}

#[test]
fn the_041_channel_transfer_posts_hash_as_the_node_says() {
    let b = blocks("deploy/testdata/l1sig-fetch-041/blocks-slot_from=6273068&slot_to=6278067.json");
    let era_hex = "c0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf";
    let (posts, _) = encode::extract(&b, &h32(4), &encode::era_of(era_hex).unwrap(), true).unwrap();
    let keys = keys_of(&read_json("deploy/testdata/l1sig-fetch-041/channel.json"));
    let posts = encode::finish_posts(posts, &keys);
    let ids: Vec<_> = posts.iter().map(|p| p.lez_block_id.unwrap()).collect();
    assert_eq!(ids, (24986..24997).collect::<Vec<_>>());
    assert!(posts.iter().all(|p| p.lez_hash_ok && p.signer_index.is_some()));
    let p = posts.iter().find(|p| p.lez_block_id == Some(24991)).unwrap();
    assert_eq!(&p.tx[..64], era_hex);
    assert_eq!(&p.tx[64..68], "0311", "three ops, the inscription first");
    assert_eq!(
        p.msg_id,
        "7bf699a296b124c2c580bb691ac9c52b2d732ce9a051fdf08f3b67e6da210909"
    );
    // the plain 0.3.4 format does not hash to the node's
    assert!(encode::extract(&b, &h32(4), &Era::V034, true).is_err());
}

#[test]
fn op_layouts() {
    let ch = h32(4);
    let ids = [h32(0x11), h32(0x22)];
    assert_eq!(
        encode::enc_channel_withdraw(&json!({"channel_id": ch, "inputs": ids})).unwrap(),
        abi::unhex(&format!("{ch}02{}{}", ids[0], ids[1])).unwrap()
    );
    // the node's own fixtures (lez-bridge/l1sig/testdata/node-op-vectors.json)
    let v = read_json("lez-bridge/l1sig/testdata/node-op-vectors.json");
    let rc3 = &v["rc3"];
    let ins = abi::unhex(rc3["INSCRIPTION_PAYLOAD_HEX"].as_str().unwrap()).unwrap();
    // channel 32 || u32le len || inscription || parent 32 || signer 32
    let n = u32::from_le_bytes(ins[32..36].try_into().unwrap()) as usize;
    let pl = json!({
        "channel_id": abi::hex(&ins[..32]),
        "inscription": abi::hex(&ins[36..36 + n]),
        "parent": abi::hex(&ins[36 + n..68 + n]),
        "signer": abi::hex(&ins[68 + n..]),
    });
    assert_eq!(encode::enc_inscription(&pl).unwrap(), ins);
    let cfg = abi::unhex(rc3["CHANNEL_CONFIG_PAYLOAD_HEX"].as_str().unwrap()).unwrap();
    let k = u16::from_le_bytes([cfg[64], cfg[65]]) as usize;
    let at = 66 + 32 * k;
    let pl = json!({
        "channel": abi::hex(&cfg[..32]),
        "parent": abi::hex(&cfg[32..64]),
        "keys": (0..k).map(|i| abi::hex(&cfg[66 + 32 * i..98 + 32 * i])).collect::<Vec<_>>(),
        "posting_timeframe": u32::from_le_bytes(cfg[at..at + 4].try_into().unwrap()),
        "posting_timeout": u32::from_le_bytes(cfg[at + 4..at + 8].try_into().unwrap()),
        "configuration_threshold": u16::from_le_bytes([cfg[at + 8], cfg[at + 9]]),
        "transfer_threshold": u16::from_le_bytes([cfg[at + 10], cfg[at + 11]]),
    });
    assert_eq!(encode::enc_config(&pl).unwrap(), cfg);
    let tx = json!({"ops": [{"opcode": 0x40, "payload": {}}]});
    assert_eq!(
        encode::encode_tx(&tx, &Era::V034).unwrap_err(),
        "opcode 64 has no encoder here"
    );
}

// ---- the HTTP GET ----

#[test]
fn node_urls_are_refused_when_they_could_carry_a_key() {
    assert_eq!(
        http::parse_url("http://127.0.0.1:18080/").unwrap(),
        http::NodeUrl {
            host: "127.0.0.1".into(),
            port: 18080,
            base: String::new()
        }
    );
    assert_eq!(http::parse_url("http://node").unwrap().port, 80);
    assert_eq!(http::parse_url("http://[::1]:8080/api").unwrap().base, "/api");
    for bad in [
        "https://node:8080",
        "http://user:pw@node:8080",
        "http://node/?key=1",
        "ftp://node",
        "http://",
        "http://node:x",
    ] {
        assert!(http::parse_url(bad).is_err(), "{bad}");
    }
}

/// A one-shot local server: answers each connection with the next canned reply (or sleeps).
fn serve(replies: Vec<Option<Vec<u8>>>) -> (String, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for r in replies {
            let Ok((mut c, _)) = l.accept() else { return };
            let mut buf = [0u8; 4096];
            let n = c.read(&mut buf).unwrap_or(0);
            s2.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
            match r {
                Some(bytes) => {
                    for part in bytes.chunks(7) {
                        let _ = c.write_all(part);
                    }
                }
                None => std::thread::sleep(Duration::from_secs(5)),
            }
        }
    });
    (url, seen)
}

#[test]
fn the_get_reads_length_chunked_and_closed_answers() {
    let stop = AtomicBool::new(false);
    let (url, seen) = serve(vec![
        Some(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"a\": [1]}\n".to_vec()),
        Some(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"b\"\r\n3\r\n: 2\r\n1\r\n}\r\n0\r\n\r\n"
                .to_vec(),
        ),
        Some(b"HTTP/1.0 200 OK\r\n\r\n[\"c\"]".to_vec()),
        Some(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found".to_vec()),
    ]);
    let t = Duration::from_secs(5);
    assert_eq!(
        http::get_json(&url, "/cryptarchia/info", &stop, t).unwrap(),
        json!({"a": [1]})
    );
    assert_eq!(http::get_json(&url, "/x", &stop, t).unwrap(), json!({"b": 2}));
    assert_eq!(http::get_json(&url, "/y", &stop, t).unwrap(), json!(["c"]));
    let e = http::get_json(&url, "/cryptarchia/blocks/ab", &stop, t).unwrap_err();
    assert!(e.starts_with("HTTP Error 404"), "{e}");
    let req = seen.lock().unwrap()[0].clone();
    assert!(req.starts_with("GET /cryptarchia/info HTTP/1.1\r\n"), "{req}");
    assert!(req.contains("Accept: application/json"));
}

#[test]
fn a_stop_ends_a_get_in_flight() {
    let (url, _) = serve(vec![None]);
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        s2.store(true, Ordering::SeqCst);
    });
    let t = Instant::now();
    assert_eq!(
        http::get(&url, "/slow", &stop, Duration::from_secs(60)).unwrap_err(),
        "stopped"
    );
    assert!(t.elapsed() < Duration::from_millis(800), "{:?}", t.elapsed());
    let (url, _) = serve(vec![None]);
    let never = AtomicBool::new(false);
    let e = http::get(&url, "/slow", &never, Duration::from_millis(600)).unwrap_err();
    assert!(e.contains("timed out"), "{e}");
}

#[test]
fn an_unreachable_node_is_an_error() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let stop = AtomicBool::new(false);
    assert!(http::get(&url, "/cryptarchia/info", &stop, Duration::from_secs(2)).is_err());
}

// ---- the node reader ----

/// The node's answers from a fixture folder, named as l1sig-fetch.py's fixture mode names them.
pub(crate) struct FixtureNode {
    dir: PathBuf,
    pub gets: RefCell<Vec<String>>,
    pub fail: HashMap<String, String>,
}

impl FixtureNode {
    pub fn new(rel: &str) -> Self {
        Self {
            dir: repo().join(rel),
            gets: RefCell::new(Vec::new()),
            fail: HashMap::new(),
        }
    }
}

impl NodeGet for FixtureNode {
    fn get(&self, path: &str, _stop: &AtomicBool) -> Result<Value, String> {
        self.gets.borrow_mut().push(path.to_string());
        if let Some(e) = self.fail.get(path) {
            return Err(e.clone());
        }
        let name = if let Some(q) = path.strip_prefix("/cryptarchia/blocks?") {
            format!("blocks-{q}.json")
        } else if let Some(id) = path.strip_prefix("/cryptarchia/blocks/") {
            format!("block-{id}.json")
        } else if path.starts_with("/channel/") {
            "channel.json".to_string()
        } else if path == "/cryptarchia/info" {
            "info.json".to_string()
        } else {
            return Err(format!("HTTP Error 404: {path}"));
        };
        let s = std::fs::read_to_string(self.dir.join(&name)).map_err(|e| format!("HTTP Error 404: {name}: {e}"))?;
        serde_json::from_str(&s).map_err(|e| e.to_string())
    }
}

#[test]
fn collect_by_slots_and_by_ids_through_the_node_api() {
    let stop = AtomicBool::new(false);
    let mut fx = FixtureNode::new("lez-bridge/l1sig/testdata/node-answers");
    let dead = "dead".repeat(16);
    fx.fail.insert(
        format!("/cryptarchia/blocks/{dead}"),
        "HTTP Error 404: Not Found".to_string(),
    );
    let mut l1 = HttpL1::new(&fx, &stop, Duration::ZERO);
    let ch = h32(1);
    let era = h32(0);
    let d = l1.collect(Collect::Slots(3_440_000, 3_457_999), &ch, &era).unwrap();
    assert_eq!(
        d.gets,
        [
            "/cryptarchia/blocks?slot_from=3440000&slot_to=3457999",
            &format!("/channel/{ch}")
        ]
    );
    assert!(d.posts.iter().all(|p| p.l1_final_when_read));
    assert_eq!(d.committee["configuration_threshold"], json!(3));
    let ids = vec![
        "07dd59138a90a2445d6efe438dd17f3221c5b66d26785f20313536d7951129a5".to_string(),
        dead.clone(),
    ];
    let d2 = l1.collect(Collect::Ids(&ids), &ch, &era).unwrap();
    assert_eq!(d2.unreachable.len(), 1);
    assert_eq!(d2.unreachable[0].id.as_deref(), Some(dead.as_str()));
    assert!(d2.posts.iter().all(|p| !p.l1_final_when_read));
    assert_eq!(l1.gets(), 4, "one /channel GET per reader");
    assert_eq!(fx.gets.borrow().len(), 4);
}

#[test]
fn the_reader_paces_its_gets_and_stops_between_them() {
    let stop = AtomicBool::new(false);
    let fx = FixtureNode::new("deploy/testdata/l1sig-fetch-041");
    let mut l1 = HttpL1::new(&fx, &stop, Duration::from_millis(300));
    let t = Instant::now();
    assert_eq!(
        l1.info().unwrap_err().to_string(),
        "NodeError: cryptarchia_info.tip is missing"
    );
    let _ = l1.info();
    assert!(
        t.elapsed() >= Duration::from_millis(300),
        "the second GET waits for the gap"
    );
    let mut l1 = HttpL1::new(&fx, &stop, Duration::from_secs(30));
    let _ = l1.info();
    stop.store(true, Ordering::SeqCst);
    let t = Instant::now();
    assert_eq!(l1.info().unwrap_err(), Fail::Stopped);
    assert!(t.elapsed() < Duration::from_millis(200));
}

/// The Python tests' paged header list: at most `cap` ids a page, each from its `from`, both ends included.
struct Pages {
    ids: Vec<String>,
    cap: usize,
    stop_after_first: bool,
}

impl L1 for Pages {
    fn info(&mut self) -> Result<NodeInfo, Fail> {
        unreachable!()
    }

    fn headers(&mut self, from: &str, to: &str) -> Result<Vec<String>, Fail> {
        let i = self.ids.iter().position(|x| x == from).unwrap();
        let j = self.ids.iter().position(|x| x == to).unwrap();
        let page = self.ids[i..(j + 1).min(i + self.cap)].to_vec();
        Ok(if self.stop_after_first && i > 0 {
            page[..1].to_vec()
        } else {
            page
        })
    }

    fn collect(&mut self, _: Collect<'_>, _: &str, _: &str) -> Result<node::PostsDoc, Fail> {
        unreachable!()
    }
}

#[test]
fn the_header_list_is_paged_down_to_the_lib() {
    let ids: Vec<String> = (0..1100).map(|n| format!("{n:064x}")).collect();
    let mut p = Pages {
        ids: ids.clone(),
        cap: 512,
        stop_after_first: false,
    };
    assert_eq!(node::headers_to_lib(&mut p, &ids[0], &ids[1099]).unwrap(), ids);
    assert_eq!(
        node::headers_to_lib(&mut p, &ids[0], &ids[100]).unwrap(),
        ids[..101].to_vec()
    );
    let mut cut = Pages {
        ids: ids.clone(),
        cap: 512,
        stop_after_first: true,
    };
    let e = node::headers_to_lib(&mut cut, &ids[0], &ids[1099]).unwrap_err();
    assert!(e.to_string().contains("the header list stops at"), "{e}");
    let mut tiny = Pages {
        ids: ids.clone(),
        cap: 2,
        stop_after_first: false,
    };
    assert!(node::headers_to_lib(&mut tiny, &ids[0], &ids[1099])
        .unwrap_err()
        .to_string()
        .contains("more than 40 header pages"));
}

#[test]
fn final_windows_are_cut_and_reach_the_lib() {
    assert_eq!(
        node::windows_to(&[(100, 25_099)], 40_000, 10_000),
        [
            (100, 10_099),
            (10_100, 20_099),
            (20_100, 25_099),
            (25_100, 35_099),
            (35_100, 40_000)
        ]
    );
    assert_eq!(node::windows_to(&[(5, 9)], 7, 10_000), [(5, 9)]);
    assert_eq!(
        node::windows_to(&[(6_258_563, 6_258_563)], 6_260_000, 10_000),
        [(6_258_563, 6_258_563), (6_258_564, 6_260_000)]
    );
}
