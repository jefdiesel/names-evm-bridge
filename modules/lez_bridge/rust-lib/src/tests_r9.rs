// SPDX-License-Identifier: MIT OR Apache-2.0
//! RFP-022 R9 ("Third-party component outage documented and mitigated") unit tests.
//!
//! Tests outside-service failure mitigations in `modules/lez_bridge`:
//! 1. Sepolia RPC providers (`config::SEPOLIA_FALLBACK_RPCS`, `eth::JsonRpc::with_fallbacks`):
//!    timeout, HTTP 429, HTTP 5xx (500/502/503/504/530), garbage (non-JSON HTML, truncated JSON,
//!    null/malformed JSON result), Tenderly's log-range refusal ("over 1,400 blocks"),
//!    PublicNode's pruned logs ("pruned history unavailable"), missing `eth_getProof` at an old
//!    block ("missing trie node" / null / pruned), per-provider span isolation, no cache
//!    poisoning, all-providers-down plain outage + recovery when any one answers, and user-set
//!    RPC ordering / no-silent-fallback policy.

use super::*;
use crate::config::{DEFAULT_SEPOLIA_PROOF_RPC, DEFAULT_SEPOLIA_RPC, SEPOLIA_FALLBACK_RPCS};
use crate::eth::{
    parse_http_json_response, read_vault_deposits, DepositRead, EthSource, JsonRpc,
    JsonRpcTransport, ReaderState, DEFAULT_LOG_SPAN,
};
use crate::lez::{LezRpc, Problem};
use crate::retry::clock::FakeClock;
use crate::retry::has_raw_error_details;
use crate::wallet::stand_in;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "lez-bridge-r9-{tag}-{}-{:x}",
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

// ============================================================================
// Multi-provider in-process JSON-RPC transport (zero network, zero sockets)
// ============================================================================

#[derive(Clone, Debug)]
enum ProviderMode {
    /// Answers all methods normally from the fixture data (optional `eth_getLogs` max span).
    Healthy { log_max_span: Option<u64> },
    /// Transport timeout.
    Timeout,
    /// HTTP 429 rate-limit.
    Http429,
    /// HTTP 5xx (500, 502, 503, 504, 530) with HTML error body.
    Http5xx(u16),
    /// Non-JSON HTML/garbage with HTTP 200.
    GarbageHtml,
    /// Valid JSON-RPC 200 envelope with null or wrong-typed result.
    GarbageResult(Value),
    /// Tenderly-style log-range refusal on `eth_getLogs` above `max_blocks`; healthy on other calls.
    LogRangeLimit { max_blocks: u64, message: String },
    /// PublicNode-style pruned logs on `eth_getLogs` (and pruned `eth_getProof`); healthy on blocks/calls.
    PrunedLogsAndProof,
    /// Pruned provider that answers HTTP 200 `[]` (silent short read) on `eth_getLogs`.
    SilentShortLogs,
    /// Missing/pruned `eth_getProof` at blocks older than `cutoff`; healthy on everything else.
    MissingOldProof { cutoff: u64, reply_null: bool },
    /// Genuine contract revert on `eth_call`.
    ContractRevert,
}

struct MultiProviderTransport {
    modes: Mutex<HashMap<String, ProviderMode>>,
    calls: Mutex<Vec<(String, String)>>,
    log_ranges: Mutex<Vec<(String, u64, u64)>>,
    logs_fixture: Vec<Value>,
    proof_fixture: Value,
    latest_block: u64,
    finalized_block: u64,
    deposit_count: u64,
    chain_id: u64,
}

impl MultiProviderTransport {
    fn new(logs_fixture: Vec<Value>, proof_fixture: Value, latest_block: u64, finalized_block: u64) -> Self {
        let deposit_count = logs_fixture.len() as u64;
        Self {
            modes: Mutex::new(HashMap::new()),
            calls: Mutex::new(Vec::new()),
            log_ranges: Mutex::new(Vec::new()),
            logs_fixture,
            proof_fixture,
            latest_block,
            finalized_block,
            deposit_count,
            chain_id: 11_155_111,
        }
    }

    fn set_mode(&self, url: &str, mode: ProviderMode) {
        self.modes.lock().unwrap().insert(url.to_owned(), mode);
    }

    fn calls_for(&self, url: &str) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(u, _)| u == url)
            .map(|(_, m)| m.clone())
            .collect()
    }

    fn clear_logs(&self) {
        self.calls.lock().unwrap().clear();
        self.log_ranges.lock().unwrap().clear();
    }

    fn healthy_result(&self, method: &str, params: &Value, log_max_span: Option<u64>, url: &str) -> Result<Value, String> {
        match method {
            "eth_chainId" => Ok(json!(format!("0x{:x}", self.chain_id))),
            "eth_getCode" => Ok(json!("0x6080604052")),
            "eth_getBlockByNumber" => {
                let tag = params[0].as_str().unwrap_or("latest");
                let num = if tag == "finalized" { self.finalized_block } else { self.latest_block };
                Ok(json!({
                    "number": format!("0x{num:x}"),
                    "hash": format!("0x{:064x}", num),
                    "timestamp": format!("0x{:x}", 1_700_000_000u64 + num),
                }))
            }
            "eth_call" => {
                let data = params[0]["data"].as_str().unwrap_or("");
                let sel_dep_count = format!("0x{}", util::to_hex(&util::selector("depositCount()")));
                let sel_verifier = format!("0x{}", util::to_hex(&util::selector("verifier()")));
                let sel_contest = format!("0x{}", util::to_hex(&util::selector("CONTEST_WINDOW()")));
                if data.eq_ignore_ascii_case(&sel_dep_count) {
                    Ok(json!(format!("0x{:064x}", self.deposit_count)))
                } else if data.eq_ignore_ascii_case(&sel_verifier) {
                    Ok(json!("0x000000000000000000000000000000000000000000000000000000000000beef"))
                } else if data.eq_ignore_ascii_case(&sel_contest) {
                    Ok(json!(format!("0x{:064x}", 3600u64)))
                } else {
                    Ok(json!(format!("0x{:064x}", 42u64)))
                }
            }
            "eth_getLogs" => {
                let f = params[0]["fromBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                let t = params[0]["toBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                self.log_ranges.lock().unwrap().push((url.to_owned(), f, t));
                let span = t.saturating_sub(f).saturating_add(1);
                if let Some(max) = log_max_span {
                    if span > max {
                        let body = json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": { "code": -32005, "message": format!("Maximum allowed number of requested blocks is {max}") }
                        });
                        return parse_http_json_response(url, method, 200, body.to_string().as_bytes());
                    }
                }
                let matched: Vec<Value> = self
                    .logs_fixture
                    .iter()
                    .filter(|l| eth::quantity(&l["blockNumber"]).is_some_and(|b| b >= f && b <= t))
                    .cloned()
                    .collect();
                Ok(Value::Array(matched))
            }
            "eth_getProof" => Ok(self.proof_fixture.clone()),
            _ => Ok(Value::Null),
        }
    }
}

/// Every read builds a new client: only the first may wait for a server that isn't there.
#[test]
fn a_server_nobody_can_reach_is_asked_last_by_the_next_reads_too() {
    let (dead, good) = ("https://unreachable-server.test", "https://reachable-server.test");
    let t = Arc::new(MultiProviderTransport::new(vec![], Value::Null, 12_000_000, 11_999_900));
    t.set_mode(good, ProviderMode::Healthy { log_max_span: None });
    let read = |urls: (&str, &str)| JsonRpc::with_transport(urls.0, t.clone()).with_fallbacks(vec![urls.1.to_owned()]).with_process_span_cache().chain_id();
    let asked = |url: &str| t.calls.lock().unwrap().iter().filter(|(u, _)| u == url).count();
    for _ in 0..4 {
        read((dead, good)).unwrap();
    }
    assert_eq!((asked(dead), asked(good)), (1, 4), "the dead one costs its wait once");
    let all = JsonRpc::with_transport(dead, t.clone()).with_fallbacks(vec![good.to_owned()]).with_process_span_cache().calls(&[1; 20], &[vec![0; 4], vec![1; 4]]);
    assert!(all.unwrap().iter().all(|r| r.is_ok()));
    assert_eq!(asked(dead), 1, "nor does a batch wait for it");
    // The only one left is still tried, and once it answers it is first again.
    t.set_mode(good, ProviderMode::Timeout);
    t.set_mode(dead, ProviderMode::Healthy { log_max_span: None });
    read((dead, good)).unwrap();
    let before = asked(good);
    read((dead, good)).unwrap();
    assert_eq!(asked(good), before, "the server that came back is asked first");
}

/// Real sockets on this machine: a server that hangs, one with a filter's page, one that sends you elsewhere, one that
/// isn't what the address says (no certificate) and a closed one. Each costs seconds at most and the next one answers.
#[test]
fn a_blocked_hijacked_or_hanging_server_costs_seconds_and_with_none_left_it_says_so() {
    use std::io::{Read, Write};
    fn serve(reply: Option<&'static str>) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("127.0.0.1:{}", l.local_addr().unwrap().port());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for c in l.incoming() {
                let mut c = c.unwrap();
                match reply {
                    Some(r) => {
                        let _ = c.read(&mut [0u8; 4096]);
                        let _ = c.write_all(r.as_bytes());
                    }
                    None => held.push(c),
                }
            }
        });
        at
    }
    let page = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 20\r\nConnection: close\r\n\r\n<html>Blocked</html>";
    let forbidden = "HTTP/1.1 403 Forbidden\r\nContent-Length: 7\r\nConnection: close\r\n\r\nblocked";
    let elsewhere = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let answer = "HTTP/1.1 200 OK\r\nContent-Length: 44\r\nConnection: close\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"0xaa36a7\"}";
    let closed = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().port() };
    let good = format!("http://{}", serve(Some(answer)));
    let bad = [
        ("a filter's page", format!("http://{}", serve(Some(page)))),
        ("refused by a filter", format!("http://{}", serve(Some(forbidden)))),
        ("a redirect", format!("http://{}", serve(Some(elsewhere)))),
        ("no certificate", format!("https://{}", serve(Some(page)))),
        ("closed", format!("http://127.0.0.1:{closed}")),
        ("hanging", format!("http://{}", serve(None))),
    ];
    for (what, url) in &bad {
        for (turn, most_s) in [(1, 7), (2, 1)] {
            let t = std::time::Instant::now();
            let got = JsonRpc::new(url).with_fallbacks(vec![good.clone()]).chain_id();
            assert_eq!(got, Ok(11_155_111), "{what}, read {turn}");
            assert!(t.elapsed().as_secs() < most_s, "{what}, read {turn}: {:?}", t.elapsed());
        }
    }
    // None left: said as such, and the next read doesn't wait for them all again.
    let all = || JsonRpc::new(&bad[0].1).with_fallbacks(vec![bad[3].1.clone(), bad[4].1.clone()]).chain_id().unwrap_err();
    for _ in 0..2 {
        let e = all();
        assert!(e.starts_with("could not reach Ethereum: none of its 3 servers gives an answer."), "{e}");
    }
}

impl JsonRpcTransport for MultiProviderTransport {
    fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, String> {
        self.calls.lock().unwrap().push((url.to_owned(), method.to_owned()));
        let params = &body["params"];
        let mode = self
            .modes
            .lock()
            .unwrap()
            .get(url)
            .cloned()
            .unwrap_or(ProviderMode::Timeout);
        match mode {
            ProviderMode::Healthy { log_max_span } => self.healthy_result(method, params, log_max_span, url),
            ProviderMode::Timeout => Err(format!(
                "the Ethereum RPC {url} did not answer in time; try again, or choose another in Settings"
            )),
            ProviderMode::Http429 => {
                let err_body = br#"{"error":{"code":429,"message":"Too Many Requests"}}"#;
                parse_http_json_response(url, method, 429, err_body)
            }
            ProviderMode::Http5xx(code) => {
                let html = format!("<html><body>{code} Upstream Error</body></html>");
                parse_http_json_response(url, method, code, html.as_bytes())
            }
            ProviderMode::GarbageHtml => {
                parse_http_json_response(url, method, 200, b"<html>502 Bad Gateway</html>")
            }
            ProviderMode::GarbageResult(val) => {
                let ok_body = json!({ "jsonrpc": "2.0", "id": 1, "result": val });
                parse_http_json_response(url, method, 200, ok_body.to_string().as_bytes())
            }
            ProviderMode::LogRangeLimit { max_blocks, message } => {
                if method == "eth_getLogs" {
                    let f = params[0]["fromBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                    let t = params[0]["toBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                    self.log_ranges.lock().unwrap().push((url.to_owned(), f, t));
                    if t.saturating_sub(f).saturating_add(1) > max_blocks {
                        let err_body = json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": { "code": -32602, "message": "invalid params", "data": message }
                        });
                        return parse_http_json_response(url, method, 200, err_body.to_string().as_bytes());
                    }
                }
                self.healthy_result(method, params, Some(max_blocks), url)
            }
            ProviderMode::PrunedLogsAndProof => match method {
                "eth_getLogs" => {
                    let err_body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": -32000, "message": "pruned history unavailable" }
                    });
                    parse_http_json_response(url, method, 200, err_body.to_string().as_bytes())
                }
                "eth_getProof" => {
                    let err_body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": -32000, "message": "missing trie node (pruned state)" }
                    });
                    parse_http_json_response(url, method, 200, err_body.to_string().as_bytes())
                }
                _ => self.healthy_result(method, params, None, url),
            },
            ProviderMode::SilentShortLogs => match method {
                "eth_getLogs" => {
                    let f = params[0]["fromBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                    let t = params[0]["toBlock"].as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).unwrap_or(0);
                    self.log_ranges.lock().unwrap().push((url.to_owned(), f, t));
                    Ok(json!([]))
                }
                _ => self.healthy_result(method, params, None, url),
            },
            ProviderMode::MissingOldProof { cutoff, reply_null } => {
                if method == "eth_getProof" {
                    let blk = params[2]
                        .as_str()
                        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                        .unwrap_or(0);
                    if blk < cutoff {
                        if reply_null {
                            let body = json!({ "jsonrpc": "2.0", "id": 1, "result": Value::Null });
                            return parse_http_json_response(url, method, 200, body.to_string().as_bytes());
                        }
                        let err_body = json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "error": { "code": -32000, "message": "missing trie node: historical state not available" }
                        });
                        return parse_http_json_response(url, method, 200, err_body.to_string().as_bytes());
                    }
                }
                self.healthy_result(method, params, None, url)
            }
            ProviderMode::ContractRevert => {
                if method == "eth_call" {
                    let err_body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": 3, "message": "execution reverted" }
                    });
                    return parse_http_json_response(url, method, 200, err_body.to_string().as_bytes());
                }
                self.healthy_result(method, params, None, url)
            }
        }
    }

    fn post_batch(&self, url: &str, batch: &Value) -> Option<Result<Vec<Value>, String>> {
        self.calls.lock().unwrap().push((url.to_owned(), "eth_call_batch".to_owned()));
        let mode = self.modes.lock().unwrap().get(url).cloned()?;
        match mode {
            ProviderMode::Healthy { .. } | ProviderMode::PrunedLogsAndProof | ProviderMode::SilentShortLogs | ProviderMode::LogRangeLimit { .. } | ProviderMode::MissingOldProof { .. } => {
                let items = batch.as_array()?;
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let id = item["id"].clone();
                    let res = self.healthy_result("eth_call", &item["params"], None, url).ok()?;
                    out.push(json!({ "jsonrpc": "2.0", "id": id, "result": res }));
                }
                Some(Ok(out))
            }
            ProviderMode::GarbageResult(val) => {
                let items = batch.as_array()?;
                Some(Ok(items.iter().map(|i| json!({ "jsonrpc": "2.0", "id": i["id"], "result": val })).collect()))
            }
            ProviderMode::Timeout | ProviderMode::Http429 | ProviderMode::Http5xx(_) | ProviderMode::GarbageHtml => None,
            ProviderMode::ContractRevert => {
                let items = batch.as_array()?;
                Some(Ok(items
                    .iter()
                    .map(|i| json!({ "jsonrpc": "2.0", "id": i["id"], "error": { "code": 3, "message": "execution reverted" } }))
                    .collect()))
            }
        }
    }
}

fn sample_logs_and_proof() -> (Vec<Value>, Value, u64, u64) {
    let logs_doc: Value = serde_json::from_str(include_str!("../testdata/eth/logs.json")).unwrap();
    let logs = logs_doc["result"].as_array().unwrap().clone();
    let first = eth::quantity(&logs[0]["blockNumber"]).unwrap();
    let last = eth::quantity(&logs[logs.len() - 1]["blockNumber"]).unwrap();
    let proof: Value = serde_json::from_str(include_str!("../testdata/eth/attested/proof.json")).unwrap();
    let proof_res = proof.get("result").cloned().unwrap_or(proof);
    (logs, proof_res, first, last)
}

#[test]
fn r9_sepolia_fallbacks_handle_every_failure_kind_and_isolate_provider_spans() {
    stand_in::reset();
    let (logs, proof, first_blk, last_blk) = sample_logs_and_proof();
    let from = first_blk.saturating_sub(2_000);
    let finalized = last_blk + 50;
    let latest = last_blk + 60;
    let vault = [0x12u8; 20];
    let slot = [0x34u8; 32];
    let dep_count_call = util::selector("depositCount()");

    let p1 = SEPOLIA_FALLBACK_RPCS[0]; // Tenderly
    let p2 = SEPOLIA_FALLBACK_RPCS[1]; // PublicNode
    let p3 = SEPOLIA_FALLBACK_RPCS[2]; // thirdweb

    // Reference answers from a single healthy provider.
    let healthy_t = Arc::new(MultiProviderTransport::new(logs.clone(), proof.clone(), latest, finalized));
    healthy_t.set_mode(p1, ProviderMode::Healthy { log_max_span: None });
    let healthy_rpc = JsonRpc::with_transport(p1, healthy_t);
    let ref_call = healthy_rpc.call(&vault, &dep_count_call).unwrap();
    let ref_block = healthy_rpc.block("finalized").unwrap();
    let ref_proof = healthy_rpc.get_proof(&vault, &[slot], first_blk).unwrap();
    let ref_dir = temp_dir("r9-ref");
    let mut ref_reader = ReaderState::default();
    let DepositRead::Done(ref_events) = read_vault_deposits(
        &healthy_rpc,
        &ref_dir,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut ref_reader,
    )
    .unwrap() else {
        panic!("expected healthy Done");
    };

    // 1. Timeout, HTTP 429, HTTP 5xx (500/502/503/504/530), garbage HTML, and garbage JSON result
    //    on P1: each read moves cleanly to P2 and returns the exact same answer as healthy.
    let transport = Arc::new(MultiProviderTransport::new(logs.clone(), proof.clone(), latest, finalized));
    let rpc = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect());
    assert_eq!(rpc.fallbacks, vec![p2.to_owned(), p3.to_owned()]);

    let p1_failures = vec![
        ProviderMode::Timeout,
        ProviderMode::Http429,
        ProviderMode::Http5xx(500),
        ProviderMode::Http5xx(502),
        ProviderMode::Http5xx(503),
        ProviderMode::Http5xx(504),
        ProviderMode::Http5xx(530),
        ProviderMode::GarbageHtml,
        ProviderMode::GarbageResult(Value::Null),
        ProviderMode::GarbageResult(json!("not-hex-at-all")),
    ];
    for mode in p1_failures {
        transport.clear_logs();
        transport.set_mode(p1, mode.clone());
        transport.set_mode(p2, ProviderMode::Healthy { log_max_span: None });
        transport.set_mode(p3, ProviderMode::Healthy { log_max_span: None });

        let got_call = rpc.call(&vault, &dep_count_call).unwrap_or_else(|e| panic!("call failed on {mode:?}: {e}"));
        assert_eq!(got_call, ref_call, "call mismatch on {mode:?}");
        assert!(!transport.calls_for(p1).is_empty(), "must try P1 first for {mode:?}");
        assert!(!transport.calls_for(p2).is_empty(), "must move to P2 for {mode:?}");
        assert_eq!(rpc.active_provider(), p2);

        let got_batch = rpc.calls(&vault, &[dep_count_call.to_vec()]).unwrap();
        assert_eq!(got_batch[0].as_ref().unwrap(), &ref_call, "batch call mismatch on {mode:?}");

        let got_block = rpc.block("finalized").unwrap_or_else(|e| panic!("block failed on {mode:?}: {e}"));
        assert_eq!(got_block.number, ref_block.number, "block mismatch on {mode:?}");
        assert_eq!(got_block.hash, ref_block.hash);
    }

    // 2. Genuine contract revert on P1 must stop immediately (NOT retry fallbacks).
    transport.clear_logs();
    transport.set_mode(p1, ProviderMode::ContractRevert);
    transport.set_mode(p2, ProviderMode::Healthy { log_max_span: None });
    let rev = rpc.call(&vault, &dep_count_call).unwrap_err();
    assert!(rev.contains("execution reverted"), "{rev}");
    assert!(transport.calls_for(p2).is_empty(), "genuine contract revert must not fall back to P2");

    // 3. Log-range refusal on P1 (Tenderly "over 1,400 blocks") + PublicNode's pruned logs on P2
    //    -> moves to P3 (thirdweb), returns exact same deposit events, and keeps span limits per provider!
    transport.clear_logs();
    transport.set_mode(
        p1,
        ProviderMode::LogRangeLimit {
            max_blocks: 1400,
            message: "Block range too large: maximum 1400 blocks without an access key".to_owned(),
        },
    );
    transport.set_mode(p2, ProviderMode::PrunedLogsAndProof);
    transport.set_mode(p3, ProviderMode::Healthy { log_max_span: None });

    let dir_logs = temp_dir("r9-logs-fallback");
    let mut reader = ReaderState::default();
    let DepositRead::Done(got_events) = read_vault_deposits(
        &rpc,
        &dir_logs,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
    )
    .unwrap() else {
        panic!("expected Done from P3 fallback");
    };
    assert_eq!(got_events, ref_events, "fallback log scan must match healthy provider identically");
    assert_eq!(rpc.learned_provider_span(p1), Some(1400), "P1 span limit learned for P1 only");
    assert_eq!(rpc.learned_provider_span(p3), None, "P3 must NOT inherit P1's 1400 limit");
    assert_eq!(
        reader.span_for(11_155_111, p3),
        DEFAULT_LOG_SPAN,
        "P3 ReaderState span must not be poisoned by P1"
    );

    // 4. Primary down (429), P2 pruned, P3 has a 1,000-block limit:
    //    read_vault_deposits shrinks to 1,000 for P3, completes identically, AND does NOT poison P1's span!
    transport.clear_logs();
    transport.set_mode(p1, ProviderMode::Http429);
    transport.set_mode(p2, ProviderMode::PrunedLogsAndProof);
    transport.set_mode(p3, ProviderMode::Healthy { log_max_span: Some(1000) });

    let dir_p3 = temp_dir("r9-p3-1000");
    let rpc_p3 = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect());
    let mut reader_p3 = ReaderState::default();
    let DepositRead::Done(got_p3) = read_vault_deposits(
        &rpc_p3,
        &dir_p3,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader_p3,
    )
    .unwrap() else {
        panic!("expected Done from P3 at span 1000");
    };
    assert_eq!(got_p3, ref_events);
    assert_eq!(
        reader_p3.span_by_provider.get(&(11_155_111, p3.to_owned())),
        Some(&1000),
        "P3's 1000-block limit stored under P3"
    );
    assert_eq!(
        reader_p3.span_for(11_155_111, p1),
        DEFAULT_LOG_SPAN,
        "P1 must NOT be poisoned by P3's 1000-block limit"
    );
    assert!(
        !reader_p3.span_by_chain.contains_key(&11_155_111),
        "span_by_chain must not be poisoned by fallback P3's limit"
    );

    // 5. Missing `eth_getProof` at an old block (both "missing trie node" error and `result: null`):
    //    P1 missing old proof, P2 pruned -> moves to P3 and returns the exact same proof!
    for reply_null in [false, true] {
        transport.clear_logs();
        transport.set_mode(p1, ProviderMode::MissingOldProof { cutoff: first_blk + 100, reply_null });
        transport.set_mode(p2, ProviderMode::PrunedLogsAndProof);
        transport.set_mode(p3, ProviderMode::Healthy { log_max_span: None });

        let got_proof = rpc.get_proof(&vault, &[slot], first_blk).unwrap();
        assert_eq!(got_proof, ref_proof, "proof fallback mismatch (reply_null={reply_null})");
        assert!(!transport.calls_for(p1).is_empty());
        assert!(!transport.calls_for(p2).is_empty());
        assert!(!transport.calls_for(p3).is_empty());
        assert_eq!(rpc.active_provider(), p3);
    }

    let _ = std::fs::remove_dir_all(ref_dir);
    let _ = std::fs::remove_dir_all(dir_logs);
    let _ = std::fs::remove_dir_all(dir_p3);
}

struct HealthyLezForR9 {
    tip: u64,
}
impl LezRpc for HealthyLezForR9 {
    fn describe(&self) -> String {
        "r9-healthy-lez".to_owned()
    }
    fn call(&self, method: &str, _params: Value) -> Result<Value, Problem> {
        match method {
            "getLastBlockId" => Ok(json!(self.tip)),
            "getAccount" => Ok(Value::Null),
            _ => Ok(Value::Null),
        }
    }
}

#[test]
fn r9_all_sepolia_providers_down_shows_plain_outage_note_and_resumes_when_any_one_answers() {
    stand_in::reset();
    let _clock = FakeClock::new(1_700_000_000_000);
    let (_logs, proof, first_blk, _last_blk) = sample_logs_and_proof();

    let p1 = SEPOLIA_FALLBACK_RPCS[0];
    let p2 = SEPOLIA_FALLBACK_RPCS[1];
    let p3 = SEPOLIA_FALLBACK_RPCS[2];

    let dir = temp_dir("r9-all-down");
    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    let finalized = d.vault_create_block + 50;
    let latest = d.vault_create_block + 60;

    let transport = Arc::new(MultiProviderTransport::new(Vec::new(), proof, latest, finalized));
    // All 3 Sepolia providers down with different failure kinds (timeout, 429, 503).
    transport.set_mode(p1, ProviderMode::Timeout);
    transport.set_mode(p2, ProviderMode::Http429);
    transport.set_mode(p3, ProviderMode::Http5xx(503));

    b.relayed.rpc_override = Some(Arc::new(HealthyLezForR9 { tip: 500 }));
    b.eth_override = Some(Box::new(
        JsonRpc::with_transport(p1, transport.clone())
            .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect()),
    ));

    // Seed a stored deposit bound to the current deployment so deposits_now exercises Ethereum reads.
    let mut dep = store::new_deposit(
        &eth::addr_hex(&d.tokens[0].eth_token),
        &d.tokens[0].symbol,
        0,
        10_000_000_000_000_000,
        "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "private",
        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "0x1111111111111111111111111111111111111111111111111111111111111111",
        "wallet",
    );
    dep["deployment"] = json!(d.name);
    b.store().put_deposit(dep).unwrap();

    // All providers down -> deposits_now produces Round 29's plain Ethereum outage note, no cache poisoned.
    let out_down = ok(&b.deposits());
    let row0 = &out_down["deposits"][0];
    assert_eq!(row0["busy"], true, "{out_down}");
    let note = row0["note"].as_str().or_else(|| row0["stage_text"].as_str()).unwrap_or("");
    assert!(!note.is_empty(), "expected plain outage note: {out_down}");
    assert!(note.to_ascii_lowercase().contains("ethereum"), "{note:?}");
    assert!(!has_raw_error_details(note), "outage note leaked raw error: {note:?}");
    assert!(!transport.calls_for(p1).is_empty());
    assert!(!transport.calls_for(p2).is_empty());
    assert!(!transport.calls_for(p3).is_empty());
    assert!(b.registry_cache.is_none(), "no registry cache poisoned while all providers down");
    assert!(
        b.relayed.gate_cache.lock().unwrap().is_empty(),
        "no committee gate cache poisoned while all providers down"
    );

    // Advance past backoff (2s) and bring ONLY P3 (thirdweb) back online while P1 & P2 stay down!
    _clock.advance_s(3);
    transport.set_mode(p3, ProviderMode::Healthy { log_max_span: None });

    let out_up = ok(&b.deposits());
    assert_eq!(out_up["finalized_block"], finalized, "deposits() must resume when P3 answers: {out_up}");
    assert_ne!(out_up["deposits"][0]["busy"], true, "{out_up}");

    let rpc = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect());
    assert_eq!(rpc.chain_id().unwrap(), 11_155_111);
    assert_eq!(rpc.active_provider(), p3);
    let blk = rpc.block("finalized").unwrap();
    assert_eq!(blk.number, finalized);
    assert!(rpc.get_proof(&d.vault, &[[0x55u8; 32]], first_blk).is_ok());

    // Committee gate probe succeeds cleanly through P3 without poisoning gate_cache.
    let gate = b.committee_gate(&d).unwrap();
    assert!(gate.is_some(), "committee gate should resolve once P3 answers");

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn r9_user_set_rpc_choice_is_first_and_fallbacks_only_where_config_allows() {
    stand_in::reset();
    // 1. Default Sepolia RPC gets SEPOLIA_FALLBACK_RPCS in order (Tenderly -> PublicNode -> thirdweb).
    let def_fb = sepolia_fallbacks(11_155_111, DEFAULT_SEPOLIA_RPC);
    assert_eq!(
        def_fb,
        SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()
    );
    let def_rpc = JsonRpc::new(DEFAULT_SEPOLIA_RPC).with_fallbacks(def_fb);
    assert_eq!(def_rpc.url, DEFAULT_SEPOLIA_RPC);
    assert_eq!(
        def_rpc.fallbacks,
        vec![SEPOLIA_FALLBACK_RPCS[1].to_owned(), SEPOLIA_FALLBACK_RPCS[2].to_owned()]
    );

    // 2. A user-set custom Sepolia RPC gets NO silent third-party fallbacks (user's choice only).
    let custom = "https://my-private-sepolia.example/";
    let custom_fb = sepolia_fallbacks(11_155_111, custom);
    assert!(custom_fb.is_empty(), "user-set RPC must NOT silently add public fallbacks: {custom_fb:?}");

    // Non-Sepolia chain also gets no Sepolia fallbacks.
    assert!(sepolia_fallbacks(1, DEFAULT_SEPOLIA_RPC).is_empty());

    // Verify user-set RPC fails directly without contacting any third-party fallback URL.
    let (logs, proof, _, last_blk) = sample_logs_and_proof();
    let transport = Arc::new(MultiProviderTransport::new(logs, proof, last_blk + 10, last_blk));
    transport.set_mode(custom, ProviderMode::Timeout);
    transport.set_mode(SEPOLIA_FALLBACK_RPCS[1], ProviderMode::Healthy { log_max_span: None });
    let user_rpc = JsonRpc::with_transport(custom, transport.clone()).with_fallbacks(custom_fb);
    assert!(user_rpc.chain_id().is_err());
    assert_eq!(transport.calls_for(custom).len(), 1, "user's RPC must be tried first");
    assert!(
        transport.calls_for(SEPOLIA_FALLBACK_RPCS[1]).is_empty(),
        "public fallback must NOT be called for a user-set custom RPC"
    );

    // 3. Proof RPC policy in config.rs: user's custom non-PublicNode choice first; PublicNode
    //    skipped in favor of DEFAULT_SEPOLIA_PROOF_RPC.
    let mut cfg = Config::default();
    assert_eq!(cfg.proof_rpc_for(11_155_111), Some(DEFAULT_SEPOLIA_PROOF_RPC));
    cfg.eth_proof_rpc = vec![(11_155_111, "https://my-archive.example/".to_owned())];
    assert_eq!(cfg.proof_rpc_for(11_155_111), Some("https://my-archive.example/"));
    cfg.eth_proof_rpc = vec![(11_155_111, SEPOLIA_FALLBACK_RPCS[1].to_owned())];
    assert_eq!(cfg.proof_rpc_for(11_155_111), Some(DEFAULT_SEPOLIA_PROOF_RPC));
}

// ============================================================================
// R9 Part 2: The bridge's claim relay — down, busy, or refusing
// ============================================================================

fn word_u64(v: u64) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[24..].copy_from_slice(&v.to_be_bytes());
    w
}

fn word_address(a: &[u8; 20]) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[12..].copy_from_slice(a);
    w
}

struct RelayTestLez {
    accounts: Mutex<HashMap<String, Value>>,
    relay_info_reply: Mutex<Result<Value, Problem>>,
    relay_claim_replies: Mutex<std::collections::VecDeque<Result<Value, Problem>>>,
    on_relay_claim: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    calls: Mutex<Vec<String>>,
    fee: Mutex<(u64, u64)>,
    tip: Mutex<u64>,
    channel_hex: String,
}

impl LezRpc for RelayTestLez {
    fn describe(&self) -> String {
        "r9-relay-test-lez".to_owned()
    }
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        self.calls.lock().unwrap().push(method.to_owned());
        match method {
            "getLastBlockId" => Ok(json!(*self.tip.lock().unwrap())),
            "getAccount" => Ok(self
                .accounts
                .lock()
                .unwrap()
                .get(params[0].as_str().unwrap_or_default())
                .cloned()
                .unwrap_or(Value::Null)),
            "getFeeState" => {
                let (e, s) = *self.fee.lock().unwrap();
                Ok(json!({ "base_fee_exec": e, "base_fee_stor": s }))
            }
            "getChannelId" => Ok(json!(self.channel_hex)),
            "bridge_relayInfo" => self.relay_info_reply.lock().unwrap().clone(),
            "bridge_relayClaim" => {
                if let Some(cb) = self.on_relay_claim.lock().unwrap().as_ref() {
                    cb();
                }
                self.relay_claim_replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({ "ok": true, "tx_hash": "ee".repeat(32) })))
            }
            "getTransaction" => Ok(Value::Null),
            "getAccountsNonces" => Ok(json!([0, 0])),
            other => Err(Problem::new("refused", format!("unexpected {other}"))),
        }
    }
}

struct PublicClaimEth {
    vault: [u8; 20],
    logs: Vec<Value>,
    finalized: u64,
    latest: u64,
}

impl EthSource for PublicClaimEth {
    fn describe(&self) -> String {
        "r9-public-claim-eth".to_owned()
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        if *to == self.vault && data.len() >= 4 && data[..4] == util::selector("depositCount()") {
            return Ok(word_u64(self.logs.len() as u64).to_vec());
        }
        Ok(vec![0u8; 32])
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        let n = if tag == "finalized" { self.finalized } else { self.latest };
        Ok(eth::BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: 1_700_000_000 })
    }
    fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> {
        Ok(None)
    }
    fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
        if *to != self.vault {
            return Ok(Vec::new());
        }
        Ok(self
            .logs
            .iter()
            .filter(|l| eth::quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to_blk))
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

fn encode_standin_config(d: &Deployment, lez_chain_id: [u8; 32]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&util::hex32(&d.cfg_id).unwrap());
    b.extend_from_slice(&d.vault);
    b.extend_from_slice(&d.chain_id.to_le_bytes());
    b.extend_from_slice(&lez_chain_id);
    b.extend_from_slice(&[0u8; 32]); // zone_id
    b.extend_from_slice(&util::lez_account(&d.token_program).unwrap());
    b.extend_from_slice(&[1u8; 32]); // admin
    b.push(0); // pending_admin = None
    b.extend_from_slice(&[2u8; 32]); // freezer
    b.extend_from_slice(&[3u8; 32]); // attestor
    b.push(0); // mint_frozen
    b.push(0); // burn_frozen
    b.extend_from_slice(&(d.tokens.len() as u32).to_le_bytes());
    for t in &d.tokens {
        b.extend_from_slice(&t.eth_token);
        b.extend_from_slice(&util::lez_account(&t.definition).unwrap());
        b.push(t.decimals);
        let denoms = if t.denoms.is_empty() {
            vec![100_000_000u128]
        } else {
            t.denoms.clone()
        };
        b.extend_from_slice(&(denoms.len() as u32).to_le_bytes());
        for dm in &denoms {
            b.extend_from_slice(&dm.to_le_bytes());
        }
        b.extend_from_slice(&(denoms.len() as u32).to_le_bytes());
        for _ in &denoms {
            b.extend_from_slice(&0u64.to_le_bytes());
        }
        b.extend_from_slice(&(denoms.len() as u32).to_le_bytes());
        for _ in &denoms {
            b.extend_from_slice(&0u64.to_le_bytes());
        }
        b.extend_from_slice(&0u128.to_le_bytes());
        b.extend_from_slice(&0u128.to_le_bytes());
        b.push(1); // registered
        b.push(0); // mint_frozen
        b.push(0); // burn_frozen
    }
    b.push(0); // root_source = 0 (operator-attested stand-in)
    b.extend_from_slice(&0u128.to_le_bytes()); // sponsor_amount
    b
}

fn assert_plain_self_paid_offer(msg: &str) {
    let low = msg.to_ascii_lowercase();
    assert!(!msg.is_empty());
    assert!(
        low.contains("self-paid") || low.contains("pays its own fee"),
        "expected plain self-paid path offer, got: {msg:?}"
    );
    assert!(
        !has_raw_error_details(msg),
        "self-paid message must not leak raw error details: {msg:?}"
    );
}

#[test]
fn r9_public_claim_relay_down_busy_or_refusing_offers_self_paid_in_plain_text_and_never_sends_twice() {
    stand_in::reset();
    let clock = FakeClock::new(1_700_000_000_000);
    let dir = temp_dir("r9-public-relay");
    let mut b = new_bridge(dir.clone());
    // Default deployment is v5 (stand-in with claim relay "rpc").
    let d = b.deployment().clone();
    assert_eq!(d.relay, "rpc");

    let tok = &d.tokens[0];
    let denom = tok.denoms[0];
    let claimer = [0x41u8; 32];
    let claimer_b58 = lez::b58(&claimer);
    let secret = [0x42u8; 32];
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let commitment = wallet::deposit_commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let leaf = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &commitment);
    let path = relayed::merkle_path(&[leaf], 0);
    let root = relayed::merkle_root(&leaf, 0, &path);

    let mut log_data = Vec::with_capacity(4 * 32);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&commitment);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&root);
    let dep_block = d.vault_create_block + 5;
    let dep_log = json!({
        "address": eth::addr_hex(&d.vault),
        "blockNumber": format!("0x{dep_block:x}"),
        "transactionHash": format!("0x{}", "12".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&tok.eth_token))],
        "data": hex0x(&log_data),
    });

    let claim_file = json!({
        "format": "logos-bridge-claim",
        "version": 1,
        "chainId": d.chain_id.to_string(),
        "vault": hex0x(&d.vault),
        "cfgId": d.cfg_id,
        "token": { "address": hex0x(&tok.eth_token), "symbol": tok.symbol, "decimals": tok.decimals },
        "denominationIndex": 0,
        "amount": denom.to_string(),
        "logosAccount": format!("Public/{claimer_b58}"),
        "claimKey": hex0x(&secret),
        "commitment": hex0x(&commitment),
    })
    .to_string();

    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let cfg_pda = lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED));
    let root_pda = lez::b58(&lez::pda(&bridge, &lez::root_seed(&root)));
    let nf = relayed::claim_nullifier(&secret, &claimer, &tok.eth_token, denom);
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nf)));
    let channel = [0x99u8; 32];
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT";

    let mut accounts = HashMap::new();
    accounts.insert(
        cfg_pda,
        json!({ "data": { "actor_states": { &d.bridge_program: encode_standin_config(&d, channel) } } }),
    );
    accounts.insert(
        root_pda,
        json!({ "data": { "actor_states": { &d.bridge_program: [1u8] } } }),
    );
    let stake_prog = lez::system_program_id(b"sequencer_stake");
    let stake_prog_b58 = lez::b58(&stake_prog);
    let stake_pda = lez::b58(&lez::pda(&stake_prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
    let mut stake_raw = vec![0u8, 1u8];
    stake_raw.extend_from_slice(&channel);
    accounts.insert(
        stake_pda,
        json!({ "data": { "actor_states": { stake_prog_b58: stake_raw } } }),
    );

    let lez = Arc::new(RelayTestLez {
        accounts: Mutex::new(accounts),
        relay_info_reply: Mutex::new(Ok(json!({
            "payer": payer,
            "bridge": d.bridge_program,
            "max_gas": 250_000,
            "max_fee": "2500000"
        }))),
        relay_claim_replies: Mutex::new(std::collections::VecDeque::new()),
        on_relay_claim: Mutex::new(None),
        calls: Mutex::new(Vec::new()),
        fee: Mutex::new((1, 1)),
        tip: Mutex::new(100),
        channel_hex: util::to_hex(&channel),
    });
    b.relayed.rpc_override = Some(lez.clone());
    b.eth_override = Some(Box::new(PublicClaimEth {
        vault: d.vault,
        logs: vec![dep_log],
        finalized: dep_block + 50,
        latest: dep_block + 60,
    }));

    // 1. At relayed_claim_check: relay down, busy, refusing, serving another bridge, or fee over cap
    //    all return ok=false with plain text offering the self-paid path and zero raw error details.
    let check_cases: Vec<(&str, Result<Value, Problem>, (u64, u64))> = vec![
        (
            "relay_unavailable",
            Err(lez::http_status_problem("https://lez.example/", "bridge_relayInfo", 502, None, r#"{"error":{"message":"relay unreachable"}}"#)),
            (1, 1),
        ),
        (
            "relay_unavailable",
            Err(lez::http_transport_problem("https://lez.example/", "timed out reading response")),
            (1, 1),
        ),
        (
            "relay_busy",
            Err(lez::http_status_problem("https://lez.example/", "bridge_relayInfo", 503, Some(8), r#"{"error":{"message":"relay busy"}}"#)),
            (1, 1),
        ),
        (
            "relay_refused",
            Err(Problem::new("refused", "https://lez.example/ refused bridge_relayInfo: relay disabled".to_owned())),
            (1, 1),
        ),
        (
            "relay_refused",
            Ok(json!({ "payer": payer, "bridge": "other-bridge", "max_gas": 250_000, "max_fee": "2500000" })),
            (1, 1),
        ),
        (
            "relay_cap",
            Ok(json!({ "payer": payer, "bridge": d.bridge_program, "max_gas": 250_000, "max_fee": "100" })),
            (100, 100),
        ),
    ];
    for (want_code, reply, fee) in check_cases {
        *lez.relay_info_reply.lock().unwrap() = reply;
        *lez.fee.lock().unwrap() = fee;
        let chk = b.relayed_check_opts(&claim_file, &json!({ "wallet_hint": false }));
        assert_eq!(chk["ok"], false, "expected refusal for {want_code}: {chk}");
        assert_eq!(chk["error"]["code"], want_code, "{chk}");
        assert_plain_self_paid_offer(chk["error"]["message"].as_str().unwrap_or(""));
    }

    // 2. Relay recovers -> check succeeds; submit signed tx into a running job.
    *lez.relay_info_reply.lock().unwrap() = Ok(json!({
        "payer": payer,
        "bridge": d.bridge_program,
        "max_gas": 250_000,
        "max_fee": "2500000"
    }));
    *lez.fee.lock().unwrap() = (1, 1);
    let chk_ok = b.relayed_check_opts(
        &claim_file,
        &json!({ "wallet_hint": false, "claim_early": true, "confirm_weaker": true }),
    );
    assert_eq!(chk_ok["ok"], true, "{chk_ok}");
    let cid = chk_ok["id"].as_str().unwrap().to_owned();

    // Queue: relay busy (503) -> pre-send relay down (502 "nothing was sent") -> ambiguous timeout where tx actually lands on LEZ!
    lez.relay_claim_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
        "https://lez.example/",
        "bridge_relayClaim",
        503,
        Some(5),
        r#"{"error":{"message":"relay busy; retry later"}}"#,
    )));
    lez.relay_claim_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
        "https://lez.example/",
        "bridge_relayClaim",
        502,
        None,
        r#"{"error":{"message":"relay unavailable; nothing was sent"}}"#,
    )));
    lez.relay_claim_replies.lock().unwrap().push_back(Err(lez::http_transport_problem(
        "https://lez.example/",
        "timed out reading response",
    )));

    // First attempt: relay busy (503) -> job stays running, backs off 5s, offers self-paid in plain note.
    let s1 = ok(&b.relayed_claim_submit(cid.clone(), "deadbeef".to_owned()));
    let jid = s1["id"].as_str().unwrap().to_owned();
    assert_eq!(s1["state"], "running", "{s1}");
    assert_eq!(s1["phase"], "relay", "{s1}");
    assert_plain_self_paid_offer(s1["note"].as_str().unwrap_or(""));

    // Second attempt after 5s: relay down (502) -> job stays running, backs off 5s, offers self-paid.
    clock.advance_s(5);
    let s2 = ok(&b.relayed_claim_status(jid.clone()));
    assert_eq!(s2["state"], "running", "{s2}");
    assert_plain_self_paid_offer(s2["note"].as_str().unwrap_or(""));

    // Third attempt after 5s: relay times out ambiguously AFTER landing the tx on LEZ!
    {
        let lez_ref = lez.clone();
        let nf_key = nf_pda.clone();
        let bp = d.bridge_program.clone();
        *lez.on_relay_claim.lock().unwrap() = Some(Box::new(move || {
            lez_ref
                .accounts
                .lock()
                .unwrap()
                .insert(nf_key.clone(), json!({ "data": { "actor_states": { bp.clone(): [1u8] } } }));
        }));
    }
    clock.advance_s(5);
    let s3 = ok(&b.relayed_claim_status(jid.clone()));
    assert_eq!(s3["state"], "running", "{s3}");
    let sends_before_confirm = lez
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|m| *m == "bridge_relayClaim")
        .count();
    assert_eq!(sends_before_confirm, 3);

    // Fourth poll after backoff (10s): checks nullifier PDA on LEZ first -> settles as DONE with
    // ZERO duplicate bridge_relayClaim calls!
    *lez.on_relay_claim.lock().unwrap() = None;
    clock.advance_s(10);
    let s4 = ok(&b.relayed_claim_status(jid));
    assert_eq!(s4["state"], "done", "must settle via nullifier without resending: {s4}");
    let sends_after_confirm = lez
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|m| *m == "bridge_relayClaim")
        .count();
    assert_eq!(sends_after_confirm, sends_before_confirm, "must NEVER send a landed claim twice");

    // 3. Permanent relay refusals (daily cap, out of funds, simulation refused) all offer the
    //    self-paid path in plain text and keep the deposit claimable.
    for (reason, want_code) in [
        ("the relay's daily cap is reached", "relay_cap"),
        ("the relay is out of funds", "relay_funds"),
        ("simulation refused: gas spike", "relay_refused"),
    ] {
        let mut job = json!({ "id": "j", "request": "r", "check": "c", "state": "running", "phase": "relay" });
        relayed::test_refused(&mut b, &mut job, reason);
        assert_eq!(job["state"], "failed");
        assert_eq!(job["error"]["code"], want_code);
        assert_plain_self_paid_offer(job["error"]["message"].as_str().unwrap_or(""));
    }

    let _ = std::fs::remove_dir_all(dir);
}

/// LEZ for one claimable v8 deposit; with `relay_info` set, a relay too, giving `relay_answers` in turn.
pub(crate) struct PrivateLez {
    bridge_program: String,
    attest_program: String,
    config_account: String,
    store_account: String,
    anchor_account: String,
    nullifier_account: String,
    stake_pda: String,
    stake_val: Value,
    cfg_bytes: Vec<u8>,
    store_bytes: Vec<u8>,
    anchor_bytes: Vec<u8>,
    float: Mutex<u128>,
    pub nullifier_spent: Mutex<bool>,
    outage: Mutex<Option<Problem>>,
    relay_calls: Mutex<usize>,
    pub relay_info: Mutex<Option<Value>>,
    pub relay_answers: Mutex<Vec<Result<Value, Problem>>>,
    pub relay_posts: Mutex<Vec<Value>>,
    pub txs: Mutex<Vec<String>>,
}
impl LezRpc for PrivateLez {
    fn describe(&self) -> String { "r9-private-lez".into() }
    fn call(&self, method: &str, params: Value) -> Result<Value, Problem> {
        if method == "bridge_relayInfo" {
            if let Some(v) = self.relay_info.lock().unwrap().clone() {
                return Ok(v);
            }
        }
        if method == "bridge_relayPrivateClaim" && self.relay_info.lock().unwrap().is_some() {
            self.relay_posts.lock().unwrap().push(params);
            return self.relay_answers.lock().unwrap().remove(0);
        }
        if method == "getTransaction" {
            let known = self.txs.lock().unwrap().iter().any(|t| params[0] == t.as_str());
            return Ok(if known { json!(["AAAA", 77]) } else { Value::Null });
        }
        if method.starts_with("bridge_relay") {
            *self.relay_calls.lock().unwrap() += 1;
            return Err(lez::http_status_problem(
                "https://lez.example/",
                method,
                502,
                None,
                r#"{"error":{"message":"relay unreachable"}}"#,
            ));
        }
        if let Some(p) = self.outage.lock().unwrap().clone() {
            return Err(p);
        }
        if method != "getAccount" {
            return Err(Problem::new("refused", format!("unexpected {method}")));
        }
        let id = params[0].as_str().unwrap_or_default();
        if id == self.stake_pda {
            return Ok(self.stake_val.clone());
        }
        if id == self.config_account {
            let float = *self.float.lock().unwrap();
            return Ok(json!({
                "data": {
                    "actor_states": {
                        &self.bridge_program: self.cfg_bytes,
                        lez::NATIVE: float.to_le_bytes().to_vec(),
                    }
                }
            }));
        }
        if id == self.store_account {
            return Ok(json!({ "data": { "actor_states": { &self.attest_program: self.store_bytes } } }));
        }
        if id == self.anchor_account {
            return Ok(json!({ "data": { "actor_states": { &self.attest_program: self.anchor_bytes } } }));
        }
        if id == self.nullifier_account && *self.nullifier_spent.lock().unwrap() {
            return Ok(json!({ "data": { "actor_states": { &self.bridge_program: [1u8] } } }));
        }
        Ok(Value::Null)
    }
}

/// A Names-mode bridge (no CLI) with one real v8 deposit under a recorded anchor, ready to be claimed.
pub(crate) struct PrivateWorld {
    pub b: Bridge,
    pub dir: std::path::PathBuf,
    pub lez: Arc<PrivateLez>,
    pub dep_id: String,
}

/// The same data folder and network after a restart of the app.
pub(crate) fn reopen(mut w: PrivateWorld) -> PrivateWorld {
    let mut b = new_bridge(w.dir.clone());
    b.cfg.deployment = w.b.cfg.deployment.clone();
    b.eth_override = w.b.eth_override.take();
    b.relayed.rpc_override = Some(w.lez.clone());
    w.b = b;
    w
}

/// `sponsor_amount` 0: the bridge pays no fees itself.
pub(crate) fn private_world(name: &str, sponsor_amount: u128) -> PrivateWorld {
    let dir = temp_dir(name);
    let mut b = new_bridge(dir.clone());
    const V8_FIXTURE: &str = include_str!("../testdata/deployment-v8-fixture.json");
    ok(&b.use_deployment(V8_FIXTURE.to_owned()));
    let v8 = b.deployment().clone();

    let tok = &v8.tokens[1]; // dUSDC
    let eth_token = tok.eth_token;
    let denom_index = 0u32;
    let denom = tok.denoms[0];
    let claimer_str = "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC";
    let claimer = util::lez_account(claimer_str).unwrap();
    let cfg_id = util::hex32(&v8.cfg_id).unwrap();
    let secret = [0x61u8; 32];
    let commitment = attested::commitment(&secret, &claimer, &eth_token, denom, &cfg_id);
    let leaf = store::deposit_leaf(&cfg_id, &eth_token, denom, &commitment);
    let path = relayed::merkle_path(&[leaf], 0);
    let root = relayed::merkle_root(&leaf, 0, &path);

    let deposit_root_slot = 7u64;
    let slot = attested::deposit_root_slot_key(&root, deposit_root_slot);
    let (state_root, proof_json) = attested::synthetic_valid_proof_json(&v8.vault, &slot, 1);

    let anchor_number = 12_200_200u64;
    let dep_block = 12_200_100u64;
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

    let mut log_data = Vec::with_capacity(4 * 32);
    log_data.extend_from_slice(&word_u64(u64::from(denom_index)));
    log_data.extend_from_slice(&commitment);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&root);
    let dep_log = json!({
        "address": eth::addr_hex(&v8.vault),
        "blockNumber": format!("0x{dep_block:x}"),
        "transactionHash": format!("0x{}", "23".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&eth_token))],
        "data": hex0x(&log_data),
    });

    struct PrivateClaimEth {
        vault: [u8; 20],
        cfg_id: [u8; 32],
        header: Value,
        proof: Value,
        logs: Vec<Value>,
        finalized: u64,
        latest: u64,
    }
    impl EthSource for PrivateClaimEth {
        fn describe(&self) -> String { "r9-private-eth".into() }
        fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
            if *to == self.vault && data.len() >= 4 {
                if data[..4] == util::selector("depositCount()") {
                    return Ok(word_u64(self.logs.len() as u64).to_vec());
                }
                if data[..4] == util::selector("cfgId()") {
                    return Ok(self.cfg_id.to_vec());
                }
            }
            Ok(vec![0u8; 32])
        }
        fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
            let n = if tag == "finalized" { self.finalized } else { self.latest };
            Ok(eth::BlockInfo { number: n, hash: format!("0x{:064x}", n), timestamp: 1_700_000_000 })
        }
        fn block_by_hash(&self, _: &str) -> Result<Option<eth::BlockInfo>, String> { Ok(None) }
        fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
            if hash.eq_ignore_ascii_case(self.header["hash"].as_str().unwrap()) {
                Ok(Some(self.header.clone()))
            } else {
                Ok(None)
            }
        }
        fn get_proof(&self, _: &[u8; 20], _: &[[u8; 32]], _: u64) -> Result<Value, String> {
            Ok(self.proof.clone())
        }
        fn logs(&self, to: &[u8; 20], _: &[u8; 32], from: u64, to_blk: u64) -> Result<Vec<Value>, String> {
            if *to != self.vault { return Ok(Vec::new()); }
            Ok(self.logs.iter().filter(|l| eth::quantity(&l["blockNumber"]).is_some_and(|b| b >= from && b <= to_blk)).cloned().collect())
        }
        fn code_len(&self, _: &[u8; 20]) -> Result<usize, String> { Ok(100) }
        fn chain_id(&self) -> Result<u64, String> { Ok(11_155_111) }
    }

    // Encode v8 attested BridgeConfig.
    let mut cfg_bytes = Vec::new();
    cfg_bytes.extend_from_slice(&cfg_id);
    cfg_bytes.extend_from_slice(&v8.vault);
    cfg_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    let lez_chain_id = v8.bridge["lez_chain_id"].as_str().and_then(|s| util::hex32(s).ok()).unwrap_or([0x42u8; 32]);
    cfg_bytes.extend_from_slice(&lez_chain_id);
    cfg_bytes.extend_from_slice(&util::hex32(&v8.lez_zone_id).unwrap_or([0x55u8; 32]));
    cfg_bytes.extend_from_slice(&util::lez_account(&v8.token_program).unwrap());
    cfg_bytes.extend_from_slice(&[1u8; 32]);
    cfg_bytes.push(0);
    cfg_bytes.extend_from_slice(&[2u8; 32]);
    cfg_bytes.extend_from_slice(&[3u8; 32]);
    cfg_bytes.push(0);
    cfg_bytes.push(0);
    cfg_bytes.extend_from_slice(&(v8.tokens.len() as u32).to_le_bytes());
    for t in &v8.tokens {
        cfg_bytes.extend_from_slice(&t.eth_token);
        cfg_bytes.extend_from_slice(&util::lez_account(&t.definition).unwrap());
        cfg_bytes.push(t.decimals);
        cfg_bytes.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for dm in &t.denoms { cfg_bytes.extend_from_slice(&dm.to_le_bytes()); }
        cfg_bytes.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for _ in &t.denoms { cfg_bytes.extend_from_slice(&0u64.to_le_bytes()); }
        cfg_bytes.extend_from_slice(&(t.denoms.len() as u32).to_le_bytes());
        for _ in &t.denoms { cfg_bytes.extend_from_slice(&0u64.to_le_bytes()); }
        cfg_bytes.extend_from_slice(&0u128.to_le_bytes());
        cfg_bytes.extend_from_slice(&0u128.to_le_bytes());
        cfg_bytes.push(1);
        cfg_bytes.push(0);
        cfg_bytes.push(0);
    }
    let ap = util::lez_account(&v8.attest_program).unwrap();
    let ai = util::hex32(&v8.attest_instance).unwrap();
    cfg_bytes.push(1);
    cfg_bytes.extend_from_slice(&ap);
    cfg_bytes.extend_from_slice(&ai);
    cfg_bytes.extend_from_slice(&deposit_root_slot.to_le_bytes());
    cfg_bytes.extend_from_slice(&sponsor_amount.to_le_bytes());

    // Light client store & anchor bytes.
    let mut store_bytes = Vec::new();
    store_bytes.extend_from_slice(&ai);
    store_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    store_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    store_bytes.extend_from_slice(&2_064u64.to_le_bytes());
    store_bytes.extend_from_slice(&[0x11; 32]);
    store_bytes.extend_from_slice(&[0x22; 32]);
    store_bytes.extend_from_slice(&[0x33; 32]);
    store_bytes.extend_from_slice(&[0x44; 32]);
    store_bytes.extend_from_slice(&anchor_hash);
    store_bytes.push(0);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&[0x55; 32]);
    store_bytes.push(0);
    store_bytes.extend_from_slice(&180u64.to_le_bytes());

    let mut anchor_bytes = Vec::new();
    anchor_bytes.extend_from_slice(&ai);
    anchor_bytes.extend_from_slice(&v8.chain_id.to_le_bytes());
    anchor_bytes.push(0);
    anchor_bytes.extend_from_slice(&anchor_hash);
    anchor_bytes.extend_from_slice(&11_858_080u64.to_le_bytes());
    anchor_bytes.extend_from_slice(&[0x44; 32]);
    anchor_bytes.push(0);

    let bp = util::lez_account(&v8.bridge_program).unwrap();
    let nf = attested::nullifier(&secret, &claimer, &eth_token, denom);
    let stake_prog = lez::system_program_id(b"sequencer_stake");
    let stake_prog_b58 = lez::b58(&stake_prog);
    let stake_pda = lez::b58(&lez::pda(&stake_prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
    let mut stake_raw = vec![0u8, 1u8];
    stake_raw.extend_from_slice(&lez_chain_id);

    let priv_lez = Arc::new(PrivateLez {
        bridge_program: v8.bridge_program.clone(),
        attest_program: v8.attest_program.clone(),
        config_account: lez::b58(&lez::pda(&bp, &lez::CONFIG_SEED)),
        store_account: lez::b58(&lez::attest_store_pda(&ap, &ai)),
        anchor_account: lez::b58(&lez::attest_anchor_pda(&ap, &ai, lez::ANCHOR_KIND_BLOCK_HASH, &anchor_hash)),
        nullifier_account: lez::b58(&lez::pda(&bp, &lez::nullifier_seed(&nf))),
        stake_pda,
        stake_val: json!({ "data": { "actor_states": { stake_prog_b58: stake_raw } } }),
        cfg_bytes,
        store_bytes,
        anchor_bytes,
        float: Mutex::new(50_000_000),
        nullifier_spent: Mutex::new(false),
        outage: Mutex::new(None),
        relay_calls: Mutex::new(0),
        relay_info: Mutex::new(None),
        relay_answers: Mutex::new(Vec::new()),
        relay_posts: Mutex::new(Vec::new()),
        txs: Mutex::new(Vec::new()),
    });

    b.relayed.rpc_override = Some(priv_lez.clone());
    b.eth_override = Some(Box::new(PrivateClaimEth {
        vault: v8.vault,
        cfg_id,
        header: header_json,
        proof: proof_json,
        logs: vec![dep_log],
        finalized: 12_200_300,
        latest: 12_200_350,
    }));

    stand_in::answer(
        "granted_accounts",
        json!({
            "connected": true,
            "accounts": [{ "account": format!("Private/{claimer_str}"), "account_kind": "private" }],
        }),
    );
    stand_in::answer(
        "token_sources",
        json!([{ "token_program": v8.token_program }]),
    );
    stand_in::answer("propose_private_call", json!({ "request": "req-priv-1", "state": "pending" }));
    stand_in::answer("request_status", json!({ "request": "req-priv-1", "state": "pending", "phase": "approve" }));

    let mut dep = store::new_deposit(
        &eth::addr_hex(&eth_token),
        "dUSDC",
        denom_index,
        denom,
        claimer_str,
        "private",
        &hex0x(&commitment),
        &hex0x(&secret),
        "imported",
    );
    dep["chain_id"] = json!(v8.chain_id);
    dep["vault"] = json!(eth::addr_hex(&v8.vault));
    dep["deployment"] = json!(v8.name);
    let dep_id = dep["id"].as_str().unwrap().to_owned();
    b.store().put_deposit(dep).unwrap();
    PrivateWorld { b, dir, lez: priv_lez, dep_id }
}

#[test]
fn r9_private_claim_waits_plainly_when_relay_or_float_unavailable_and_never_loses_or_duplicates_claim() {
    stand_in::reset();
    let clock = FakeClock::new(1_750_250_000_000);
    let sponsor_amount = 10_000_000u128;
    let PrivateWorld { mut b, dir, lez: priv_lez, dep_id } = private_world("r9-private-relay", sponsor_amount);
    let v8 = b.deployment().clone();
    let bp = util::lez_account(&v8.bridge_program).unwrap();
    let kept = b.store().deposit(&dep_id).unwrap();
    let nf = attested::nullifier(
        &[0x61u8; 32],
        &util::lez_account(kept["account"].as_str().unwrap()).unwrap(),
        &util::eth_address(kept["eth_token"].as_str().unwrap()).unwrap(),
        kept["denom"].as_str().unwrap().parse().unwrap(),
    );
    // 1. Bridge sponsor float empty (below sponsor_amount) -> private claim waits and says so plainly,
    //    deposit stays claimable in positions.json, 0 proposals sent.
    *priv_lez.float.lock().unwrap() = sponsor_amount - 1;
    let p_empty = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(p_empty["ok"], false, "{p_empty}");
    assert_eq!(p_empty["error"]["code"], "float_empty", "{p_empty}");
    let float_msg = p_empty["error"]["message"].as_str().unwrap_or("");
    assert!(float_msg.to_ascii_lowercase().contains("wait"), "{float_msg:?}");
    assert!(float_msg.to_ascii_lowercase().contains("claimable"), "{float_msg:?}");
    assert!(!has_raw_error_details(float_msg), "{float_msg:?}");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], false);

    // 2. LEZ/relay proxy down (HTTP 502 / 503 / timeout) -> private claim waits plainly (no raw URL
    //    or HTTP status leaked), deposit untouched, 0 proposals sent.
    *priv_lez.float.lock().unwrap() = 50_000_000;
    for outage in [
        lez::http_status_problem("https://lez.example/", "getAccount", 502, None, r#"{"error":{"message":"relay unreachable"}}"#),
        lez::http_status_problem("https://lez.example/", "getAccount", 503, Some(5), r#"{"error":{"message":"relay busy"}}"#),
        lez::http_transport_problem("https://lez.example/", "timed out reading response"),
    ] {
        *priv_lez.outage.lock().unwrap() = Some(outage);
        let p_down = ok(&b.claim_plan(dep_id.clone()));
        assert_eq!(p_down["ok"], false, "{p_down}");
        assert_eq!(p_down["error"]["code"], "unreachable", "{p_down}");
        let msg = p_down["error"]["message"].as_str().unwrap_or("");
        assert!(msg.to_ascii_lowercase().contains("wait"), "{msg:?}");
        assert!(msg.to_ascii_lowercase().contains("claimable"), "{msg:?}");
        assert!(!has_raw_error_details(msg), "private wait message leaked raw error: {msg:?}");
        assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], false);
    }
    *priv_lez.outage.lock().unwrap() = None;

    // 3. Recovery: even with bridge_relayInfo/bridge_relayClaim returning 502, private claim succeeds
    //    without touching the public claim relay, proposes ONCE, and a repeat `claim()` call returns
    //    the existing running job without proposing twice!
    let p_ok = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(p_ok["ok"], true, "{p_ok}");
    assert_eq!(*priv_lez.relay_calls.lock().unwrap(), 0, "private claim must not depend on public claim relay");
    let ready_at = p_ok["claim_after"].as_u64().expect("claim_after drawn");
    let wait_reply: Value = serde_json::from_str(&b.claim(dep_id.clone(), "{}".into())).unwrap();
    assert_eq!(wait_reply["success"], false);
    assert!(wait_reply["error"].as_str().unwrap_or("").contains("random privacy delay"));

    // Advance FakeClock past ready_at -> normal path succeeds WITHOUT claim_early override!
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    let job1 = ok(&b.claim(dep_id.clone(), "{}".into()));
    assert_eq!(job1["state"], "running");
    let job2 = ok(&b.claim(dep_id.clone(), "{}".into()));
    assert_eq!(job2["id"], job1["id"], "repeat claim must return existing running job");
    assert!(b.store().deposit(&dep_id).unwrap()["claim_early"].is_null());
    let propose_count = stand_in::asked()
        .into_iter()
        .filter(|(m, _)| m == "propose_private_call")
        .count();
    assert_eq!(propose_count, 1, "private claim must NEVER be proposed twice");

    // 4. Once the claim is in the LEZ blocks kept here, claim_plan marks the deposit claimed and
    //    never proposes again (no server is asked about the claim number).
    crate::tests_v8::keep_claim_block(&b, &v8, &lez::pda(&bp, &lez::nullifier_seed(&nf)));
    let p_spent = ok(&b.claim_plan(dep_id.clone()));
    assert_eq!(p_spent["ok"], false);
    assert_eq!(p_spent["error"]["code"], "already_claimed");
    assert_eq!(b.store().deposit(&dep_id).unwrap()["claimed"], true);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn r33_fallback_span_limit_never_poisons_primary_when_primary_recovers_mid_read() {
    stand_in::reset();
    let (logs, proof, first_blk, last_blk) = sample_logs_and_proof();
    // Wide enough range (> 3_000 blocks) so multiple chunks are needed after a 1_000-block shrink.
    let from = first_blk.saturating_sub(4_500);
    let finalized = last_blk + 50;
    let latest = finalized;
    let vault = [0x12u8; 20];

    let p1 = SEPOLIA_FALLBACK_RPCS[0];
    let p2 = SEPOLIA_FALLBACK_RPCS[1];
    let p3 = SEPOLIA_FALLBACK_RPCS[2];

    // Transport wrapper where P1 fails ONLY its first eth_getLogs call (so P3 shrinks chunk 1
    // to 1_000 blocks), then P1 recovers to Healthy (no span limit) for the retry and all
    // subsequent chunks!
    struct RecoveringPrimaryTransport {
        inner: Arc<MultiProviderTransport>,
        p1: String,
        p1_fail_remaining: Mutex<usize>,
    }
    impl JsonRpcTransport for RecoveringPrimaryTransport {
        fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, String> {
            if url == self.p1 && method == "eth_getLogs" {
                let mut rem = self.p1_fail_remaining.lock().unwrap();
                if *rem > 0 {
                    *rem -= 1;
                    self.inner.calls.lock().unwrap().push((url.to_owned(), method.to_owned()));
                    return parse_http_json_response(url, method, 503, b"<html>503</html>");
                }
            }
            self.inner.post(url, method, body)
        }
        fn post_batch(&self, url: &str, batch: &Value) -> Option<Result<Vec<Value>, String>> {
            self.inner.post_batch(url, batch)
        }
    }

    // 1. read_vault_deposits: P1 fails attempt 1 of chunk 1 -> P3 shrinks chunk 1 to 1_000 ->
    //    P1 recovers right on the 1_000-block retry of chunk 1 AND serves chunk 2!
    //    P1 MUST NOT inherit P3's 1_000 limit; chunk 2 MUST ask P1 for > 1_000 blocks!
    let inner = Arc::new(MultiProviderTransport::new(logs.clone(), proof.clone(), latest, finalized));
    inner.set_mode(p1, ProviderMode::Healthy { log_max_span: None });
    inner.set_mode(p2, ProviderMode::PrunedLogsAndProof);
    inner.set_mode(p3, ProviderMode::Healthy { log_max_span: Some(1_000) });
    let transport = Arc::new(RecoveringPrimaryTransport {
        inner: inner.clone(),
        p1: p1.to_owned(),
        p1_fail_remaining: Mutex::new(1),
    });
    let rpc = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect());

    let dir = temp_dir("r33-span-recover");
    let mut reader = ReaderState::default();
    let DepositRead::Done(got) = read_vault_deposits(
        &rpc,
        &dir,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
    )
    .unwrap() else {
        panic!("expected Done");
    };
    assert_eq!(got.len(), logs.len());
    assert_eq!(
        reader.span_for(11_155_111, p1),
        DEFAULT_LOG_SPAN,
        "primary P1 MUST NOT be poisoned by fallback P3's 1_000 limit"
    );
    assert!(
        !reader.span_by_chain.contains_key(&11_155_111),
        "span_by_chain must not be poisoned by fallback P3"
    );
    assert_eq!(
        reader.span_by_provider.get(&(11_155_111, p3.to_owned())),
        Some(&1_000),
        "P3's 1_000 limit must still be recorded under P3"
    );
    let p1_ranges: Vec<(u64, u64)> = inner
        .log_ranges
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, _, _)| u == p1)
        .map(|(_, f, t)| (*f, *t))
        .collect();
    assert!(
        p1_ranges.iter().any(|&(f, t)| t.saturating_sub(f) + 1 > 1_000),
        "after recovering mid-read, P1 must serve chunk 2 at > 1_000 blocks, saw: {p1_ranges:?}"
    );

    // 2. Verify learned provider spans persist into a freshly constructed SECOND JsonRpc object
    //    (as `eth_for` rebuilds JsonRpc per call): put P1 down again and request a 5_000-block
    //    eth_getLogs on the new JsonRpc seeded from `reader.provider_spans_for_chain(11_155_111)`;
    //    it must skip P3 locally with 0 new HTTP calls to P3!
    inner.clear_logs();
    *transport.p1_fail_remaining.lock().unwrap() = 10;
    let rpc_second = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect())
        .with_provider_spans(reader.provider_spans_for_chain(11_155_111));
    let wide_err = rpc_second.logs(&vault, &eth::deposit_topic(), from, from + 4_999).unwrap_err();
    assert!(wide_err.contains("1000"), "expected local cached 1000-block limit error: {wide_err}");
    assert!(
        inner.calls_for(p3).is_empty(),
        "seeded second JsonRpc must prevent sending a doomed 5_000-block request to P3: {:?}",
        inner.calls_for(p3)
    );

    // 3. read_logs_range_with_spans (used by sendback.rs and admin_eth.rs / lib.rs):
    //    P1 fails chunk 1 -> P3 shrinks to 1_000 -> P1 recovers -> P1 & span_by_chain stay clean!
    inner.clear_logs();
    let rpc2 = JsonRpc::with_transport(
        p1,
        Arc::new(RecoveringPrimaryTransport {
            inner: inner.clone(),
            p1: p1.to_owned(),
            p1_fail_remaining: Mutex::new(1),
        }),
    )
    .with_fallbacks(SEPOLIA_FALLBACK_RPCS.iter().map(|s| (*s).to_owned()).collect());
    let mut reader2 = ReaderState::default();
    let mut hints = reader2.chain_span_hints(11_155_111);
    let (range_logs, learned) = eth::read_logs_range_with_spans(
        &rpc2,
        &vault,
        &eth::deposit_topic(),
        from,
        finalized,
        &mut hints,
    )
    .unwrap();
    assert_eq!(range_logs.len(), logs.len());
    for (owner, span) in learned {
        reader2.record_provider_span(11_155_111, &owner, &rpc2.provider_key(), rpc2.has_fallbacks(), span);
    }
    assert_eq!(reader2.span_for(11_155_111, p1), DEFAULT_LOG_SPAN);
    assert!(!reader2.span_by_chain.contains_key(&11_155_111));
    assert_eq!(reader2.span_by_provider.get(&(11_155_111, p3.to_owned())), Some(&1_000));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn r34_item9_r9_public_relayed_outage_recovery_normal_delay_past_ready_at() {
    stand_in::reset();
    let clock = FakeClock::new(1_750_200_000_000);
    let dir = temp_dir("r34-r9-normal");
    let mut b = new_bridge(dir.clone());
    let d = b.deployment().clone();
    assert_eq!(d.relay, "rpc");

    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let tok = &d.tokens[0];
    let denom = tok.denoms[0];
    let claimer = util::sha256(&[b"r34-r9-claimer"]);
    let claimer_b58 = lez::b58(&claimer);
    let secret = util::sha256(&[b"r34-r9-secret"]);
    let commitment = wallet::deposit_commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let leaf = store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &commitment);
    let path = relayed::merkle_path(&[leaf], 0);
    let root = relayed::merkle_root(&leaf, 0, &path);
    let mut log_data = Vec::with_capacity(4 * 32);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&commitment);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&root);
    let dep_block = d.vault_create_block + 50;
    let dep_log = json!({
        "address": eth::addr_hex(&d.vault),
        "blockNumber": format!("0x{dep_block:x}"),
        "transactionHash": format!("0x{}", "12".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&tok.eth_token))],
        "data": hex0x(&log_data),
    });
    let claim_file = json!({
        "format": "logos-bridge-claim", "version": 1, "warning": "…", "network": "Sepolia", "chainId": "11155111",
        "vault": eth::addr_hex(&d.vault), "cfgId": d.cfg_id,
        "token": { "address": eth::addr_hex(&tok.eth_token), "symbol": tok.symbol, "decimals": tok.decimals },
        "denominationIndex": 0, "amount": denom.to_string(), "amountText": "0.01 ETH",
        "logosAccount": format!("Public/{claimer_b58}"), "claimKey": hex0x(&secret), "commitment": hex0x(&commitment),
        "createdAt": "2026-11-14T00:00:00Z",
        "deposit": { "tx": format!("0x{}", "12".repeat(32)), "block": dep_block.to_string(), "leafIndex": "0" },
    })
    .to_string();

    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let cfg_pda = lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED));
    let root_pda = lez::b58(&lez::pda(&bridge, &lez::root_seed(&root)));
    let nf = relayed::claim_nullifier(&secret, &claimer, &tok.eth_token, denom);
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nf)));
    let channel = [0x99u8; 32];
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT";

    let mut accounts = HashMap::new();
    accounts.insert(cfg_pda, json!({ "data": { "actor_states": { &d.bridge_program: encode_standin_config(&d, channel) } } }));
    accounts.insert(root_pda, json!({ "data": { "actor_states": { &d.bridge_program: [1u8] } } }));
    let stake_prog = lez::system_program_id(b"sequencer_stake");
    let stake_prog_b58 = lez::b58(&stake_prog);
    let stake_pda = lez::b58(&lez::pda(&stake_prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
    let mut stake_raw = vec![0u8, 1u8];
    stake_raw.extend_from_slice(&channel);
    accounts.insert(stake_pda, json!({ "data": { "actor_states": { stake_prog_b58: stake_raw } } }));

    let lez = Arc::new(RelayTestLez {
        accounts: Mutex::new(accounts),
        relay_info_reply: Mutex::new(Err(lez::http_status_problem("https://lez.example/", "bridge_relayInfo", 502, None, r#"{"error":{"message":"relay unreachable"}}"#))),
        relay_claim_replies: Mutex::new(std::collections::VecDeque::new()),
        on_relay_claim: Mutex::new(None),
        calls: Mutex::new(Vec::new()),
        fee: Mutex::new((1, 1)),
        tip: Mutex::new(100),
        channel_hex: util::to_hex(&channel),
    });
    b.relayed.rpc_override = Some(lez.clone());
    b.eth_override = Some(Box::new(PublicClaimEth {
        vault: d.vault,
        logs: vec![dep_log],
        finalized: dep_block + 50,
        latest: dep_block + 60,
    }));

    // 1. Relay down at check time: fails without drawing.
    let chk_down = b.relayed_check_opts(&claim_file, &json!({ "wallet_hint": false }));
    assert_eq!(chk_down["ok"], false);
    assert_eq!(chk_down["error"]["code"], "relay_unavailable");
    let dep_id = store::deposit_id(&hex0x(&commitment));
    assert!(crate::delay::get_deposit_claim_delay(&b.store(), &dep_id).unwrap().is_none());

    // 2. Relay recovers -> check draws once with NO claim_early; submit refused before ready_at.
    *lez.relay_info_reply.lock().unwrap() = Ok(json!({
        "payer": payer, "bridge": d.bridge_program, "max_gas": 250_000, "max_fee": "2500000"
    }));
    let chk_ok = b.relayed_check_opts(&claim_file, &json!({ "wallet_hint": false }));
    assert_eq!(chk_ok["ok"], true, "{chk_ok}");
    let cid = chk_ok["id"].as_str().unwrap().to_owned();
    let ready_at = chk_ok["claim_after"].as_u64().expect("claim_after drawn");
    assert!(b.relayed_submit_now(&cid, "deadbeef").unwrap_err().contains("random privacy delay"));

    // 3. Advance FakeClock past ready_at -> normal path (NO claim_early!) survives 503 outage
    //    and an ambiguous timeout where the tx lands on LEZ, settling via nullifier PDA!
    clock.advance_s(ready_at.saturating_sub(crate::delay::now_s()) + 1);
    lez.relay_claim_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
        "https://lez.example/", "bridge_relayClaim", 503, Some(5), r#"{"error":{"message":"relay busy"}}"#,
    )));
    lez.relay_claim_replies.lock().unwrap().push_back(Err(lez::http_transport_problem(
        "https://lez.example/", "timed out reading response",
    )));
    let s1 = ok(&b.relayed_claim_submit(cid, "deadbeef".to_owned()));
    let jid = s1["id"].as_str().unwrap().to_owned();
    assert_eq!(s1["phase"], "relay");
    {
        let lez_ref = lez.clone();
        let nf_key = nf_pda.clone();
        let bp = d.bridge_program.clone();
        *lez.on_relay_claim.lock().unwrap() = Some(Box::new(move || {
            lez_ref
                .accounts
                .lock()
                .unwrap()
                .insert(nf_key.clone(), json!({ "data": { "actor_states": { bp.clone(): [1u8] } } }));
        }));
    }
    clock.advance_s(5);
    let s2 = ok(&b.relayed_claim_status(jid.clone()));
    assert_eq!(s2["state"], "running");
    *lez.on_relay_claim.lock().unwrap() = None;
    clock.advance_s(10);
    let s3 = ok(&b.relayed_claim_status(jid));
    assert_eq!(s3["state"], "done", "must settle via nullifier without resending: {s3}");
    assert!(!crate::delay::get_deposit_claim_delay(&b.store(), &dep_id).unwrap().unwrap().early_override);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn r35_item10_spans_persist_across_rebuilt_jsonrpc_and_skip_failing_primary_for_read() {
    stand_in::reset();
    let (logs, proof, first_blk, last_blk) = sample_logs_and_proof();
    let from = first_blk.saturating_sub(4_500);
    let finalized = last_blk + 50;
    let latest = finalized;
    let vault = [0x34u8; 20];

    let p1 = "https://r35-item10-p1.example/";
    let p2 = "https://r35-item10-p2.example/";
    let p3 = "https://r35-item10-p3.example/";
    let fallbacks = vec![p2.to_owned(), p3.to_owned()];

    let transport = Arc::new(MultiProviderTransport::new(logs.clone(), proof, latest, finalized));
    transport.set_mode(p1, ProviderMode::Http5xx(503));
    transport.set_mode(p2, ProviderMode::PrunedLogsAndProof);
    transport.set_mode(p3, ProviderMode::Healthy { log_max_span: Some(1_000) });

    // Read 1 (first JsonRpc instance with process span cache): P1 is down for the entire 5-chunk
    // read; P3 has 1,000 cap. Once P1 fails and P3 serves chunk 1, chunks 2..5 MUST skip P1 and
    // start at P3's 1,000 cap instead of resetting to primary's cap and paying P1's failure twice
    // on every chunk!
    let dir1 = temp_dir("r35-span-read1");
    let rpc1 = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(fallbacks.clone())
        .with_process_span_cache();
    let mut reader = ReaderState::default();
    let DepositRead::Done(got1) = read_vault_deposits(
        &rpc1,
        &dir1,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
    )
    .unwrap() else {
        panic!("expected Done on read 1");
    };
    assert_eq!(got1.len(), logs.len());
    let p1_log_calls_r1 = transport
        .calls_for(p1)
        .into_iter()
        .filter(|m| m == "eth_getLogs")
        .count();
    assert!(
        p1_log_calls_r1 <= 2,
        "failing primary P1 must be skipped for the rest of the read (got {p1_log_calls_r1} eth_getLogs calls across 5 chunks)"
    );
    let p3_wide_calls_r1 = transport
        .log_ranges
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, f, t)| u == p3 && t.saturating_sub(*f) + 1 > 1_000)
        .count();
    assert!(
        p3_wide_calls_r1 <= 1,
        "P3 should only refuse >1,000 blocks once on chunk 1, got {p3_wide_calls_r1}"
    );
    assert_eq!(reader.span_by_provider.get(&(11_155_111, p3.to_owned())), Some(&1_000));
    assert_eq!(reader.span_for(11_155_111, p1), DEFAULT_LOG_SPAN);

    // Read 2 (brand-new SECOND JsonRpc object, as `eth_for` builds per call, with NO manual
    // `with_provider_spans` call — relies on process-wide learned span cache!):
    // Inside a read scope where `block("finalized")` fails on P1 and succeeds on P3, the entire
    // 5-chunk `read_vault_deposits` makes 0 `eth_getLogs` calls to P1 and 0 wide (>1,000) calls to P3!
    transport.clear_logs();
    let dir2 = temp_dir("r35-span-read2");
    let rpc2 = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(fallbacks.clone())
        .with_process_span_cache();
    assert_eq!(
        rpc2.learned_provider_span(p3),
        Some(1_000),
        "process span cache must seed rebuilt JsonRpc with P3's learned 1,000 cap"
    );
    {
        let _scope = eth::read_scope(&rpc2);
        let _ = rpc2.block("finalized").unwrap();
        let DepositRead::Done(got2) = read_vault_deposits(
            &rpc2,
            &dir2,
            11_155_111,
            &vault,
            from,
            finalized,
            latest,
            logs.len() as u64,
            Duration::from_secs(10),
            &mut reader,
        )
        .unwrap() else {
            panic!("expected Done on read 2");
        };
        assert_eq!(got2.len(), logs.len());
    }
    let p1_log_calls_r2 = transport
        .calls_for(p1)
        .into_iter()
        .filter(|m| m == "eth_getLogs")
        .count();
    assert_eq!(
        p1_log_calls_r2, 0,
        "failing primary P1 already failed on finalized block in this read -> 0 eth_getLogs calls"
    );
    let p3_wide_calls_r2 = transport
        .log_ranges
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, f, t)| u == p3 && t.saturating_sub(*f) + 1 > 1_000)
        .count();
    assert_eq!(
        p3_wide_calls_r2, 0,
        "rebuilt JsonRpc must remember P3's 1,000 cap -> 0 doomed wide eth_getLogs calls"
    );

    // Read 3 (brand-new THIRD JsonRpc object after P1 recovers): P1 is tried again (fresh read)
    // and serves the full >1,000-block range directly without being poisoned by P3's 1,000 cap!
    transport.clear_logs();
    transport.set_mode(p1, ProviderMode::Healthy { log_max_span: None });
    crate::eth::forget_gone_server(p1); // as if the time it is asked last for had passed
    let dir3 = temp_dir("r35-span-read3");
    let rpc3 = JsonRpc::with_transport(p1, transport.clone())
        .with_fallbacks(fallbacks)
        .with_process_span_cache();
    let DepositRead::Done(got3) = read_vault_deposits(
        &rpc3,
        &dir3,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
    )
    .unwrap() else {
        panic!("expected Done on read 3");
    };
    assert_eq!(got3.len(), logs.len());
    let p1_ranges_r3: Vec<(u64, u64)> = transport
        .log_ranges
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, _, _)| u == p1)
        .map(|(_, f, t)| (*f, *t))
        .collect();
    assert_eq!(p1_ranges_r3.len(), 1, "recovered P1 should serve full range in 1 call: {p1_ranges_r3:?}");
    assert!(p1_ranges_r3[0].1 - p1_ranges_r3[0].0 + 1 > 1_000);

    let _ = std::fs::remove_dir_all(dir1);
    let _ = std::fs::remove_dir_all(dir2);
    let _ = std::fs::remove_dir_all(dir3);
}

#[test]
fn r37_item4_short_read_tries_next_provider_for_deposits_and_exits() {
    stand_in::reset();
    let (logs, proof, first_blk, last_blk) = sample_logs_and_proof();
    let from = first_blk.saturating_sub(200);
    let finalized = last_blk + 20;
    let latest = finalized;
    let vault = [0x35u8; 20];

    let p1 = "https://r37-item4-p1.example/";
    let p2 = "https://r37-item4-p2.example/";
    let transport = Arc::new(MultiProviderTransport::new(logs.clone(), proof, latest, finalized));

    // 1. Deposits: primary P1 silently returns 200 OK `[]` (pruned history), fallback P2 has full
    //    history -> read_vault_deposits_typed MUST try P2 for that range and succeed with 0 outage!
    transport.set_mode(p1, ProviderMode::SilentShortLogs);
    transport.set_mode(p2, ProviderMode::Healthy { log_max_span: None });

    let dir1 = temp_dir("r37-item4-dep-ok");
    let rpc = JsonRpc::with_transport(p1, transport.clone()).with_fallbacks(vec![p2.to_owned()]);
    let mut reader = ReaderState::default();
    let res = eth::read_vault_deposits_typed(
        &rpc,
        &dir1,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
        None,
    )
    .expect("short read on P1 must try fallback P2 and succeed without outage");
    let DepositRead::Done(got) = res else { panic!("expected Done") };
    assert_eq!(got.len(), logs.len());
    assert!(
        transport.calls_for(p1).iter().any(|m| m == "eth_getLogs"),
        "P1 should be tried first"
    );
    assert!(
        transport.calls_for(p2).iter().any(|m| m == "eth_getLogs"),
        "P2 must be tried after P1 returned a short read"
    );

    // 2. Both P1 and P2 silently return short `[]`: tries both once, then returns typed short_read
    //    (transient=true) without looping infinitely.
    transport.clear_logs();
    transport.set_mode(p2, ProviderMode::SilentShortLogs);
    let dir2 = temp_dir("r37-item4-dep-both-short");
    let err = eth::read_vault_deposits_typed(
        &rpc,
        &dir2,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
        None,
    )
    .unwrap_err();
    assert!(err.short_read && err.transient, "expected transient short_read when all fallbacks short: {err:?}");
    assert_eq!(transport.calls_for(p1).iter().filter(|m| *m == "eth_getLogs").count(), 1);
    assert_eq!(transport.calls_for(p2).iter().filter(|m| *m == "eth_getLogs").count(), 1);

    // 3. P1 is short (`[]`) and P2 returns HTTP 503: must NOT fall back to pruned P1 on P2's 503!
    transport.clear_logs();
    transport.set_mode(p2, ProviderMode::Http5xx(503));
    let dir3 = temp_dir("r37-item4-dep-p2-503");
    let err_503 = eth::read_vault_deposits_typed(
        &rpc,
        &dir3,
        11_155_111,
        &vault,
        from,
        finalized,
        latest,
        logs.len() as u64,
        Duration::from_secs(10),
        &mut reader,
        None,
    )
    .unwrap_err();
    assert!(!err_503.short_read && err_503.transient, "expected transient 503 outage, not short_read from P1: {err_503:?}");
    assert_eq!(transport.calls_for(p1).iter().filter(|m| *m == "eth_getLogs").count(), 1);

    // 4. Exits (`sendback::sb_updates_typed`): primary P1 silently returns `[]` for StateUpdated
    //    logs while exitCount()==1; fallback P2 returns the StateUpdated log -> MUST succeed!
    struct ExitShortTransport {
        p1: String,
        p2: String,
        exit_leaf: [u8; 32],
        exit_root: [u8; 32],
        block: u64,
        calls: Mutex<Vec<(String, String)>>,
    }
    impl JsonRpcTransport for ExitShortTransport {
        fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, String> {
            self.calls.lock().unwrap().push((url.to_owned(), method.to_owned()));
            let params = &body["params"];
            match method {
                "eth_getBlockByNumber" => Ok(json!({
                    "number": format!("0x{:x}", self.block + 10),
                    "hash": format!("0x{:064x}", self.block + 10),
                    "timestamp": "0x65900000",
                })),
                "eth_call" => {
                    let data = params[0]["data"].as_str().unwrap_or("");
                    let sel_cnt = format!("0x{}", util::to_hex(&util::selector("exitCount()")));
                    let sel_root = format!("0x{}", util::to_hex(&util::selector("exitRoot()")));
                    if data.eq_ignore_ascii_case(&sel_cnt) {
                        Ok(json!(format!("0x{:064x}", 1u64)))
                    } else if data.eq_ignore_ascii_case(&sel_root) {
                        Ok(json!(util::hex0x(&self.exit_root)))
                    } else {
                        Ok(json!(format!("0x{:064x}", 0u64)))
                    }
                }
                "eth_getLogs" => {
                    if url == self.p1 {
                        return Ok(json!([])); // Silent short read on pruned primary!
                    }
                    // ABI-encode StateUpdated(bytes32 prev, bytes32 next, bytes32 exitRoot, uint64 first, bytes32[] leaves):
                    let mut data = Vec::with_capacity(224);
                    data.extend_from_slice(&[0u8; 32]); // prevState
                    data.extend_from_slice(&[0u8; 32]); // newState
                    data.extend_from_slice(&self.exit_root); // exitRoot
                    data.extend_from_slice(&eth::word_u64(0)); // firstExitIndex
                    data.extend_from_slice(&eth::word_u64(160)); // offset to leaves
                    data.extend_from_slice(&eth::word_u64(1)); // leaves.len()
                    data.extend_from_slice(&self.exit_leaf);
                    Ok(json!([{
                        "topics": [util::hex0x(&crate::sendback::update_topic())],
                        "data": util::hex0x(&data),
                        "blockNumber": format!("0x{:x}", self.block),
                        "transactionHash": format!("0x{}", "aa".repeat(32)),
                    }]))
                }
                _ => Ok(Value::Null),
            }
        }
        fn post_batch(&self, _: &str, _: &Value) -> Option<Result<Vec<Value>, String>> { None }
    }

    let dir4 = temp_dir("r37-item4-exits");
    let mut b = new_bridge(dir4.clone());
    let d4 = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = d4.clone();
    let exit_leaf = [0x44u8; 32];
    let exit_root = crate::relayed::merkle_root(&exit_leaf, 0, &crate::relayed::merkle_path(&[exit_leaf], 0));
    let ex_t = Arc::new(ExitShortTransport {
        p1: p1.to_owned(),
        p2: p2.to_owned(),
        exit_leaf,
        exit_root,
        block: d4.vault_create_block + 5,
        calls: Mutex::new(Vec::new()),
    });
    b.eth_override = Some(Box::new(
        JsonRpc::with_transport(p1, ex_t.clone()).with_fallbacks(vec![p2.to_owned()]),
    ));
    let (ups, leaves) = b
        .sb_updates_typed(&d4)
        .expect("short exit log read on P1 must try fallback P2 and succeed");
    assert_eq!(ups.len(), 1);
    assert_eq!(leaves, vec![exit_leaf]);
    assert!(ex_t.calls.lock().unwrap().iter().any(|(u, m)| u == p1 && m == "eth_getLogs"));
    assert!(ex_t.calls.lock().unwrap().iter().any(|(u, m)| u == p2 && m == "eth_getLogs"));

    let _ = std::fs::remove_dir_all(dir1);
    let _ = std::fs::remove_dir_all(dir2);
    let _ = std::fs::remove_dir_all(dir3);
    let _ = std::fs::remove_dir_all(dir4);
}

#[test]
fn r37_item5_soft_span_grows_back_while_stated_limit_stays_hard_cap() {
    stand_in::reset();
    let p_soft = "https://r37-item5-soft.example/";
    let p_hard = "https://r37-item5-hard.example/";

    struct SpanGrowthTransport {
        /// `(url, span_threshold, error_message)` — refuses `eth_getLogs` when span > threshold
        /// while `fail_budget > 0` (for transient "too many results") or always (for stated hard cap).
        too_many_budget: Mutex<HashMap<String, (u64, u32)>>,
        stated_cap: Mutex<HashMap<String, u64>>,
        log_spans: Mutex<Vec<(String, u64)>>,
    }
    impl JsonRpcTransport for SpanGrowthTransport {
        fn post(&self, url: &str, method: &str, body: &Value) -> Result<Value, String> {
            if method != "eth_getLogs" {
                return Ok(Value::Null);
            }
            let p = &body["params"][0];
            let f = eth::quantity(&p["fromBlock"]).unwrap_or(0);
            let t = eth::quantity(&p["toBlock"]).unwrap_or(0);
            let span = t.saturating_sub(f).saturating_add(1);
            self.log_spans.lock().unwrap().push((url.to_owned(), span));

            if let Some(&cap) = self.stated_cap.lock().unwrap().get(url) {
                if span > cap {
                    let err_body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": -32005, "message": format!("Maximum allowed number of requested blocks is {cap}") }
                    });
                    return parse_http_json_response(url, method, 200, err_body.to_string().as_bytes());
                }
            }
            if let Some(entry) = self.too_many_budget.lock().unwrap().get_mut(url) {
                if span > entry.0 && entry.1 > 0 {
                    entry.1 -= 1;
                    let err_body = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "error": { "code": -32005, "message": "too many results" }
                    });
                    return parse_http_json_response(url, method, 200, err_body.to_string().as_bytes());
                }
            }
            Ok(json!([]))
        }
        fn post_batch(&self, _: &str, _: &Value) -> Option<Result<Vec<Value>, String>> { None }
    }

    let transport = Arc::new(SpanGrowthTransport {
        too_many_budget: Mutex::new(HashMap::new()),
        stated_cap: Mutex::new(HashMap::new()),
        log_spans: Mutex::new(Vec::new()),
    });

    // 1. Unstated "too many results" error: shrinks working span from 45_000 -> 22_500 -> 11_250,
    //    does NOT keep a permanent process-wide hard cap, and grows back (doubles) after clean reads!
    transport.too_many_budget.lock().unwrap().insert(p_soft.to_owned(), (12_000, 2));
    let rpc_soft = JsonRpc::with_transport(p_soft, transport.clone()).with_process_span_cache();
    let mut reader = ReaderState::default();
    let mut hints = reader.chain_span_hints(11_155_111);
    let addr = [0x55u8; 20];
    let topic = [0x66u8; 32];

    // Scan 200,000 blocks: first chunk hits "too many results" twice (45_000 -> 22_500 -> 11_250),
    // then 4 clean chunks at 11_250 grow to 22_500, and 4 clean chunks at 22_500 grow back to 45_000!
    let _ = eth::read_logs_range_with_spans(&rpc_soft, &addr, &topic, 1, 200_000, &mut hints).unwrap();
    reader.apply_chain_span_hints(11_155_111, &hints, p_soft, false);

    let spans_soft: Vec<u64> = transport
        .log_spans
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, _)| u == p_soft)
        .map(|(_, s)| *s)
        .collect();
    assert!(
        spans_soft.contains(&11_250),
        "expected soft shrink to 11_250 on 'too many results': {spans_soft:?}"
    );
    let idx_shrunk = spans_soft.iter().position(|&s| s == 11_250).unwrap();
    assert!(
        spans_soft[idx_shrunk..].iter().any(|&s| s >= 22_500),
        "soft-shrunk span must grow back after {} clean reads: {spans_soft:?}",
        eth::SPAN_GROW_CLEAN_READS
    );
    assert!(
        spans_soft[idx_shrunk..].iter().any(|&s| s == eth::DEFAULT_LOG_SPAN),
        "soft-shrunk span must grow all the way back to DEFAULT_LOG_SPAN: {spans_soft:?}"
    );
    // Unstated error must NEVER persist as a process-wide hard cap!
    assert!(
        reader.hard_cap_by_provider.get(&(11_155_111, p_soft.to_owned())).is_none(),
        "unstated 'too many results' must not set hard_cap_by_provider"
    );
    let rpc_soft_rebuilt = JsonRpc::with_transport(p_soft, transport.clone()).with_process_span_cache();
    assert_eq!(
        rpc_soft_rebuilt.learned_provider_span(p_soft),
        None,
        "unstated 'too many results' must NOT persist in PROCESS_PROVIDER_SPANS"
    );

    // 2. Stated limit ("maximum 1000 blocks") IS kept as a hard cap (both in ReaderState and
    //    PROCESS_PROVIDER_SPANS), and a later unstated "too many results" shrinks below 1000 then
    //    grows back up to 1000 — NEVER exceeding the stated 1000 hard cap!
    transport.stated_cap.lock().unwrap().insert(p_hard.to_owned(), 1_000);
    transport.too_many_budget.lock().unwrap().insert(p_hard.to_owned(), (500, 1));
    let rpc_hard = JsonRpc::with_transport(p_hard, transport.clone()).with_process_span_cache();
    let mut hints_hard = reader.chain_span_hints(11_155_111);
    let _ = eth::read_logs_range_with_spans(&rpc_hard, &addr, &topic, 1, 10_000, &mut hints_hard).unwrap();
    reader.apply_chain_span_hints(11_155_111, &hints_hard, p_hard, false);

    assert_eq!(
        reader.hard_cap_by_provider.get(&(11_155_111, p_hard.to_owned())),
        Some(&1_000),
        "stated limit must be kept in hard_cap_by_provider"
    );
    let rpc_hard_rebuilt = JsonRpc::with_transport(p_hard, transport.clone()).with_process_span_cache();
    assert_eq!(
        rpc_hard_rebuilt.learned_provider_span(p_hard),
        Some(1_000),
        "stated limit must persist in PROCESS_PROVIDER_SPANS"
    );
    let spans_hard: Vec<u64> = transport
        .log_spans
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, _)| u == p_hard)
        .map(|(_, s)| *s)
        .collect();
    // Saw 500 (soft shrink), grew back to 1000, and after the initial 10_000 probe NEVER exceeded 1000!
    assert!(spans_hard.contains(&500), "expected soft shrink to 500: {spans_hard:?}");
    let idx_500 = spans_hard.iter().position(|&s| s == 500).unwrap();
    assert!(
        spans_hard[idx_500..].contains(&1_000),
        "span must grow back from 500 to stated cap 1_000: {spans_hard:?}"
    );
    assert!(
        spans_hard[idx_500..].iter().all(|&s| s <= 1_000),
        "span must NEVER grow past stated hard cap 1_000: {spans_hard:?}"
    );
}

#[test]
fn r37_item8_bare_502_unconfirmed_530_server_busy_and_capped_job_recovery() {
    stand_in::reset();
    let dir = temp_dir("r37-item8-r9");
    let clock = FakeClock::new(1_700_000_000_000);

    let mut b = new_bridge(dir.clone());
    let d = crate::config::builtin("bridge-test-network-v4").unwrap();
    b.cfg.deployment = d.clone();
    let tok = &d.tokens[0];
    let denom = tok.denoms[0];
    let cfg_id = util::hex32(&d.cfg_id).unwrap();
    let secret = [0x81u8; 32];
    let claimer = [0x82u8; 32];
    let claimer_b58 = lez::b58(&claimer);
    let commitment = wallet::deposit_commitment(&secret, &claimer, &tok.eth_token, denom, &cfg_id);
    let leaf = crate::store::deposit_leaf(&cfg_id, &tok.eth_token, denom, &commitment);
    let root = relayed::merkle_root(&leaf, 0, &relayed::merkle_path(&[leaf], 0));
    let dep_block = d.vault_create_block + 10;

    let mut log_data = Vec::with_capacity(128);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&commitment);
    log_data.extend_from_slice(&word_u64(0));
    log_data.extend_from_slice(&root);
    let dep_log = json!({
        "address": eth::addr_hex(&d.vault),
        "blockNumber": format!("0x{dep_block:x}"),
        "transactionHash": format!("0x{}", "81".repeat(32)),
        "topics": [hex0x(&eth::deposit_topic()), hex0x(&word_address(&tok.eth_token))],
        "data": hex0x(&log_data),
    });
    let claim_file = json!({
        "format": "logos-bridge-claim",
        "version": 1,
        "chainId": d.chain_id.to_string(),
        "vault": hex0x(&d.vault),
        "cfgId": d.cfg_id,
        "token": { "address": hex0x(&tok.eth_token), "symbol": tok.symbol, "decimals": tok.decimals },
        "denominationIndex": 0,
        "amount": denom.to_string(),
        "logosAccount": format!("Public/{claimer_b58}"),
        "claimKey": hex0x(&secret),
        "commitment": hex0x(&commitment),
    })
    .to_string();

    let bridge = util::lez_account(&d.bridge_program).unwrap();
    let cfg_pda = lez::b58(&lez::pda(&bridge, &lez::CONFIG_SEED));
    let root_pda = lez::b58(&lez::pda(&bridge, &lez::root_seed(&root)));
    let nf = relayed::claim_nullifier(&secret, &claimer, &tok.eth_token, denom);
    let nf_pda = lez::b58(&lez::pda(&bridge, &lez::nullifier_seed(&nf)));
    let channel = [0x98u8; 32];
    let payer = "1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT";

    let mut accounts = HashMap::new();
    accounts.insert(
        cfg_pda,
        json!({ "data": { "actor_states": { &d.bridge_program: encode_standin_config(&d, channel) } } }),
    );
    accounts.insert(
        root_pda,
        json!({ "data": { "actor_states": { &d.bridge_program: [1u8] } } }),
    );
    let stake_prog = lez::system_program_id(b"sequencer_stake");
    let stake_prog_b58 = lez::b58(&stake_prog);
    let stake_pda = lez::b58(&lez::pda(&stake_prog, b"/LEZ/v0.3/MinSequencerStake/0000"));
    let mut stake_raw = vec![0u8, 1u8];
    stake_raw.extend_from_slice(&channel);
    accounts.insert(
        stake_pda,
        json!({ "data": { "actor_states": { stake_prog_b58: stake_raw } } }),
    );

    let lez = Arc::new(RelayTestLez {
        accounts: Mutex::new(accounts),
        relay_info_reply: Mutex::new(Ok(json!({
            "payer": payer,
            "bridge": d.bridge_program,
            "max_gas": 250_000,
            "max_fee": "2500000"
        }))),
        relay_claim_replies: Mutex::new(std::collections::VecDeque::new()),
        on_relay_claim: Mutex::new(None),
        calls: Mutex::new(Vec::new()),
        fee: Mutex::new((1, 1)),
        tip: Mutex::new(100),
        channel_hex: util::to_hex(&channel),
    });
    b.relayed.rpc_override = Some(lez.clone());
    b.eth_override = Some(Box::new(PublicClaimEth {
        vault: d.vault,
        logs: vec![dep_log],
        finalized: dep_block + 50,
        latest: dep_block + 60,
    }));

    let relay_calls = || {
        lez.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "bridge_relayClaim")
            .count()
    };

    // Case A: Bare HTTP 502 "relay unavailable" (unlike 502 "nothing was sent" covered in
    //         r9_public_claim_relay_busy_down_and_timeout_recovery) MUST stay ambiguous (keeps
    //         may_have_posted, waits full patience without re-posting early, settles if landed).
    let chk_a = b.relayed_check_opts(
        &claim_file,
        &json!({ "wallet_hint": false, "claim_early": true, "confirm_weaker": true }),
    );
    assert_eq!(chk_a["ok"], true, "{chk_a}");
    let cid = chk_a["id"].as_str().unwrap().to_owned();
    lez.relay_claim_replies.lock().unwrap().push_back(Err(lez::http_status_problem(
        "https://lez.example/",
        "bridge_relayClaim",
        502,
        None,
        r#"{"error":{"message":"relay unavailable"}}"#,
    )));
    let sa1 = ok(&b.relayed_claim_submit(cid.clone(), "deadbeef".to_owned()));
    let jid_a = sa1["id"].as_str().unwrap().to_owned();
    assert_eq!(sa1["state"], "running", "{sa1}");
    assert_eq!(relay_calls(), 1);
    assert_eq!(
        b.wstate().unwrap()["relayed_jobs"][0]["may_have_posted"],
        true,
        "bare 502 must keep may_have_posted=true"
    );
    // 10 s later (well under 75 s patience): MUST NOT re-post on bare 502!
    clock.advance_s(10);
    let sa2 = ok(&b.relayed_claim_status(jid_a.clone()));
    assert_eq!(sa2["state"], "running");
    assert_eq!(relay_calls(), 1, "bare 502 must wait full patience before re-posting");
    // Nullifier lands -> settles as done with 0 duplicate sends!
    lez.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1u8] } } }),
    );
    clock.advance_s(10);
    let sa3 = ok(&b.relayed_claim_status(jid_a));
    assert_eq!(sa3["state"], "done", "bare 502 must settle when tx lands: {sa3}");
    assert_eq!(relay_calls(), 1);

    // Case B: Relay "the relay could not confirm the submission; the operator checks it" ->
    //         stays in flight (never fails "Nothing was sent"), waits patience, settles if landed!
    lez.accounts.lock().unwrap().remove(&nf_pda);
    let chk_b = b.relayed_check_opts(
        &claim_file,
        &json!({ "wallet_hint": false, "claim_early": true, "confirm_weaker": true }),
    );
    assert_eq!(chk_b["ok"], true, "{chk_b}");
    lez.relay_claim_replies.lock().unwrap().push_back(Ok(json!({
        "ok": false,
        "reason": "the relay could not confirm the submission; the operator checks it",
        "retry": false
    })));
    let sb1 = ok(&b.relayed_claim_submit(cid.clone(), "deadbeef".to_owned()));
    let jid_b = sb1["id"].as_str().unwrap().to_owned();
    assert_eq!(sb1["state"], "running", "unconfirmed submission must stay running: {sb1}");
    assert!(!sb1["note"].as_str().unwrap_or("").to_ascii_lowercase().contains("nothing was sent"), "{sb1}");
    let calls_b = relay_calls();
    clock.advance_s(10);
    let _ = ok(&b.relayed_claim_status(jid_b.clone()));
    assert_eq!(relay_calls(), calls_b, "unconfirmed submission must wait patience");
    lez.accounts.lock().unwrap().insert(
        nf_pda.clone(),
        json!({ "data": { "actor_states": { &d.bridge_program: [1u8] } } }),
    );
    clock.advance_s(10);
    let sb_done = ok(&b.relayed_claim_status(jid_b));
    assert_eq!(sb_done["state"], "done", "unconfirmed submission must settle when landed: {sb_done}");
    assert_eq!(relay_calls(), calls_b);

    // Case C: HTTP 530 + old 503 "server busy; retry later" + empty 503 + new 503 "server busy;
    //         retry later; nothing was sent" (Retry-After: 5) do NOT feed ambiguous_rounds cap,
    //         then 3 ambiguous failures (bare 502, 524, 500) hit the cap and END the job, and
    //         re-checking + submitting the SAME claim file gets out of the capped job cleanly!
    lez.accounts.lock().unwrap().remove(&nf_pda);
    let chk_c = b.relayed_check_opts(
        &claim_file,
        &json!({ "wallet_hint": false, "claim_early": true, "confirm_weaker": true }),
    );
    assert_eq!(chk_c["ok"], true, "{chk_c}");
    {
        let mut q = lez.relay_claim_replies.lock().unwrap();
        // 4 not_sent outages first: none may feed ambiguous_rounds!
        q.push_back(Err(lez::http_status_problem("https://lez.example/", "bridge_relayClaim", 530, None, "")));
        q.push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "bridge_relayClaim",
            503,
            None,
            r#"{"error":{"message":"server busy; retry later"}}"#,
        )));
        q.push_back(Err(lez::http_status_problem("https://lez.example/", "bridge_relayClaim", 503, Some(5), "")));
        q.push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "bridge_relayClaim",
            503,
            Some(5),
            r#"{"error":{"message":"server busy; retry later; nothing was sent"}}"#,
        )));
        // Followed by 3 genuinely ambiguous failures: bare 502, Cloudflare 524, HTTP 500.
        q.push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "bridge_relayClaim",
            502,
            None,
            r#"{"error":{"message":"relay unavailable"}}"#,
        )));
        q.push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "bridge_relayClaim",
            524,
            None,
            "<html>524</html>",
        )));
        q.push_back(Err(lez::http_status_problem(
            "https://lez.example/",
            "bridge_relayClaim",
            500,
            None,
            "<html>500</html>",
        )));
    }
    let sc1 = ok(&b.relayed_claim_submit(cid.clone(), "deadbeef".to_owned()));
    let jid_c = sc1["id"].as_str().unwrap().to_owned();
    assert_eq!(sc1["state"], "running", "{sc1}");
    // Step through the 4 not_sent outages: ambiguous_rounds MUST stay 0!
    for idx in 1..=4usize {
        let jobs = b.wstate().unwrap()["relayed_jobs"].as_array().unwrap().clone();
        let cur = jobs.iter().find(|j| j["id"] == jid_c.as_str()).unwrap();
        assert_eq!(
            cur["ambiguous_rounds"].as_u64().unwrap_or(0),
            0,
            "not_sent outage #{idx} must NOT increment ambiguous_rounds: {cur}"
        );
        clock.advance_s(60);
        if idx < 4 {
            let s = ok(&b.relayed_claim_status(jid_c.clone()));
            assert_eq!(s["state"], "running", "not_sent outage #{idx}: {s}");
        }
    }
    // Now step through the 3 ambiguous rounds + full patience each:
    for round in 1..=3usize {
        let s = ok(&b.relayed_claim_status(jid_c.clone()));
        assert_eq!(s["state"], "running", "ambiguous round {round}: {s}");
        *lez.tip.lock().unwrap() += relayed::CONFIRM_PATIENCE_BLOCKS + 1;
        clock.advance_ms(relayed::CONFIRM_PATIENCE_MS + 5_000);
    }
    // Final patience check sees nullifier unspent and no nonce moved -> job ENDS (failed)!
    let capped = ok(&b.relayed_claim_status(jid_c.clone()));
    assert_eq!(capped["state"], "failed", "capped job must end cleanly: {capped}");
    assert_eq!(capped["error"]["code"], "relay_ambiguous_capped");
    assert_plain_self_paid_offer(capped["error"]["message"].as_str().unwrap_or(""));

    // Getting out of the capped job: re-check and submit the SAME claim file (same deterministic
    // check_id) -> starts a brand-new job (new id!) and submits cleanly!
    let chk_fresh = b.relayed_check_opts(
        &claim_file,
        &json!({ "wallet_hint": false, "claim_early": true, "confirm_weaker": true }),
    );
    assert_eq!(chk_fresh["ok"], true, "{chk_fresh}");
    assert_eq!(chk_fresh["id"], cid, "check_id is deterministic for the same claim");
    let fresh = ok(&b.relayed_claim_submit(cid, "deadbeef".to_owned()));
    assert_ne!(
        fresh["id"].as_str().unwrap(),
        jid_c,
        "must start a fresh job instead of handing back the old capped job"
    );
    assert_eq!(fresh["phase"], "confirm", "fresh job after capped job must submit cleanly: {fresh}");
    assert_eq!(fresh["tx"], "ee".repeat(32));

    let _ = std::fs::remove_dir_all(dir);
}
