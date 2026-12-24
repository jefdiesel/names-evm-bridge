//! The module must agree with the Python tools: every case of `deploy/test_l1sig_watch.py` and
//! `deploy/test_l1sig_watchd.py` the job can express, recorded by `testdata/outbound_watch/make-agreement.py` from
//! the Python itself (`agreement.json`), replayed here on the Rust check and tick with stand-ins built from the same
//! recording: the gate (the tests' FakeRpc / Gate), the node (their FakeNode) and the same REAL posts. Same exit
//! code, level, lines, evidence bytes, anchors, calls and node reads. The only differences allowed are the few
//! texts that name the Python's own command line, in [`TRANSLATE`].

use super::abi;
use super::check::{check, CheckArgs, Source};
use super::encode::Post;
use super::gate::{Finality, Gate, GateRpc};
use super::node::{Collect, NodeInfo, PostsDoc, L1};
use super::tests::read_json;
use super::watch::{self, Level, TickSource, WatchConfig};
use super::Fail;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const POSTS: &str = "deploy/testdata/l1sig-watch/posts-24740-24781.json";

/// Python text -> the module's, where the Python names its own flags.
const TRANSLATE: &[(&str, &str)] = &[
    (
        "blocks (give --submit-tx, or a larger --lookback)",
        "blocks below block 9000000 (give a larger lookback_blocks)",
    ),
    (
        "Give the pending one's --submit-tx, or none",
        "Give the pending one's submit, or none",
    ),
    (
        "OSError: connection refused",
        "RpcError: eth_blockNumber: eth_rpc_module: connection refused",
    ),
];

fn translate(s: &str) -> String {
    let mut s = s.to_string();
    for (a, b) in TRANSLATE {
        s = s.replace(a, b);
    }
    // the remedy for an unknown start slot: set-start there, the job's start_msg here
    if let Some(i) = s.find("(l1sig-watchd.py set-start --dir <W> --msg 0x") {
        let rest = &s[i..];
        let msg_at = "(l1sig-watchd.py set-start --dir <W> --msg 0x".len();
        if let Some(j) = rest.find(" --slot <its L1 slot>)") {
            let msg = rest[msg_at..j].to_string();
            let old = &rest[..j + " --slot <its L1 slot>)".len()];
            let new =
                format!("(configure jobs.outbound_watch.start_msg {{\"msg\": \"0x{msg}\", \"slot\": <its L1 slot>}})");
            s = s.replacen(old, &new, 1);
        }
    }
    s
}

struct Fixture {
    doc: PostsDoc,
    by_msg: HashMap<String, Post>,
    blobs: HashMap<String, String>,
}

fn fixture(blobs: &Value) -> Fixture {
    let doc: PostsDoc = serde_json::from_value(read_json(POSTS)).unwrap();
    let by_msg = doc.posts.iter().map(|p| (p.msg_id.clone(), p.clone())).collect();
    let blobs = blobs
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
        .collect();
    Fixture { doc, by_msg, blobs }
}

impl Fixture {
    fn post(&self, v: &Value) -> Post {
        match v {
            Value::String(m) => self.by_msg[m].clone(),
            other => serde_json::from_value(other.clone()).unwrap(),
        }
    }

    fn doc(&self, d: &Value) -> PostsDoc {
        let posts = match &d["posts"] {
            Value::String(s) if s == "fixture" => self.doc.posts.clone(),
            Value::Object(o) => {
                let mut p = self.doc.posts.clone();
                p.extend(o["fixture_then"].as_array().unwrap().iter().map(|v| self.post(v)));
                p
            }
            Value::Array(a) => a.iter().map(|v| self.post(v)).collect(),
            other => panic!("posts {other}"),
        };
        PostsDoc {
            what: String::new(),
            channel: d["channel"].as_str().unwrap().to_string(),
            era: d["era"].as_str().map(str::to_string),
            committee: Value::Null,
            posts,
            configs: Vec::new(),
            unreachable: serde_json::from_value(d.get("unreachable").cloned().unwrap_or(json!([]))).unwrap(),
            anomalies: Vec::new(),
            gets: serde_json::from_value(d.get("gets").cloned().unwrap_or(json!([]))).unwrap(),
            read: d.get("read").map(|r| serde_json::from_value(r.clone()).unwrap()),
        }
    }

    fn docs(&self, source: &Value) -> Vec<(String, PostsDoc)> {
        source["docs"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, d)| (format!("posts-{i}.json"), self.doc(d)))
            .collect()
    }
}

/// The tests' FakeRpc (and the daemon tests' Gate), answering from the recording.
struct FakeGate<'a> {
    rec: &'a Value,
    blobs: &'a HashMap<String, String>,
    calls: RefCell<Vec<String>>,
    /// Every call in order: "head" for eth_blockNumber, the selector for an eth_call.
    order: RefCell<Vec<String>>,
}

impl<'a> FakeGate<'a> {
    fn new(rec: &'a Value, fx: &'a Fixture) -> Self {
        Self {
            rec,
            blobs: &fx.blobs,
            calls: RefCell::new(Vec::new()),
            order: RefCell::new(Vec::new()),
        }
    }

    fn s(&self, k: &str) -> String {
        let v = self.rec[k].as_str().unwrap_or_else(|| panic!("{k} not recorded"));
        self.blobs.get(v).cloned().unwrap_or_else(|| v.to_string())
    }

    fn counts(&self) -> BTreeMap<String, u64> {
        let mut m = BTreeMap::new();
        for c in self.calls.borrow().iter() {
            *m.entry(c.clone()).or_insert(0) += 1;
        }
        m
    }
}

fn word(n: u64) -> String {
    format!("0x{n:064x}")
}

impl GateRpc for FakeGate<'_> {
    fn raw_rpc(&self, method: &str, params_json: &str, _timeout: Duration) -> Result<String, String> {
        if self.rec["broken"].as_bool().unwrap() {
            return Err("connection refused".to_string());
        }
        let p: Value = serde_json::from_str(params_json).unwrap();
        if method != "eth_blockNumber" {
            self.calls.borrow_mut().push(method.to_string());
        }
        self.order.borrow_mut().push(match method {
            "eth_blockNumber" => "head".to_string(),
            "eth_call" => p[0]["data"].as_str().unwrap()[2..10].to_string(),
            m => m.to_string(),
        });
        let result = match method {
            "eth_blockNumber" => json!(format!("{:#x}", 9_000_000)),
            "eth_call" => {
                let data = p[0]["data"].as_str().unwrap();
                let (sel, arg) = (&data[2..10], &data[10..]);
                let empty: Vec<&str> = self.rec["empty"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|x| x.as_str().unwrap())
                    .collect();
                let tip_or_halted = sel == abi::SEL_TIP || sel == abi::SEL_HALTED;
                json!(if empty.contains(&sel) && !tip_or_halted {
                    "0x".to_string()
                } else {
                    match sel {
                        abi::SEL_EJECTED => word(
                            self.rec["ejected"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|k| k.as_str() == Some(arg)) as u64,
                        ),
                        abi::SEL_ALARM_EPOCH => {
                            word(self.rec["alarm_epoch"].get(arg).and_then(Value::as_u64).unwrap_or(0))
                        }
                        abi::SEL_EPOCH => self.s("epoch"),
                        abi::SEL_DISPUTE => self.s("dispute"),
                        abi::SEL_PENDING => self.s("pending"),
                        abi::SEL_CONTEST_WINDOW => self.s("window"),
                        abi::SEL_KEYS => self.s("keys"),
                        abi::SEL_CHANNEL => self.s("channel"),
                        abi::SEL_ERA => self.s("era"),
                        abi::SEL_TIP => self.s("tip"),
                        abi::SEL_HALTED => self.s("halted"),
                        other => panic!("selector {other}"),
                    }
                })
            }
            "eth_getLogs" => {
                let lo = abi::quantity(p[0]["fromBlock"].as_str().unwrap()).unwrap();
                let hi = abi::quantity(p[0]["toBlock"].as_str().unwrap()).unwrap();
                if !self.rec["no_logs"].as_bool().unwrap() && lo <= 8_998_500 && 8_998_500 <= hi {
                    json!([{
                        "data": format!("0x{}{}", self.s("log_digest"), "00".repeat(160)),
                        "transactionHash": format!("0x{}", "7e".repeat(32)),
                    }])
                } else {
                    json!([])
                }
            }
            "eth_getTransactionByHash" => json!({"to": self.s("gate"), "input": self.s("tx_input")}),
            other => panic!("method {other}"),
        };
        Ok(json!({"ok": true, "result": result}).to_string())
    }
}

/// The tests' FakeNode: the LIB at slot 6260000, posts 24740..24761 final, the rest above it among 1,100 ids.
struct FakeNode<'a> {
    fx: &'a Fixture,
    cut: bool,
    drop: Option<(u64, u64)>,
    ids: Vec<String>,
    block_ids: Option<Vec<String>>,
    slots: Vec<(u64, u64)>,
}

const LIB: u64 = 6_260_000;

impl<'a> FakeNode<'a> {
    fn new(fx: &'a Fixture, source: &Value) -> Self {
        let mut above: Vec<&Post> = fx.doc.posts.iter().filter(|p| p.l1_slot > LIB).collect();
        above.sort_by_key(|p| std::cmp::Reverse(p.l1_slot));
        let mut ids: Vec<String> = (1..1100).map(|n| format!("{n:064x}")).collect();
        for (k, q) in above.iter().enumerate() {
            ids[k * 40] = q.l1_block_id.clone();
        }
        ids.push("ee".repeat(32));
        let drop = source["drop"]
            .as_array()
            .map(|d| (d[0].as_u64().unwrap(), d[1].as_u64().unwrap()));
        Self {
            fx,
            cut: source["cut"].as_bool().unwrap_or(false),
            drop,
            ids,
            block_ids: None,
            slots: Vec::new(),
        }
    }

    fn at(&self, id: &str) -> usize {
        self.ids.iter().position(|x| x == id).unwrap()
    }
}

impl L1 for FakeNode<'_> {
    fn info(&mut self) -> Result<NodeInfo, Fail> {
        Ok(NodeInfo {
            tip: self.ids[0].clone(),
            lib: self.ids.last().unwrap().clone(),
            slot: 6_262_000,
            lib_slot: LIB,
        })
    }

    fn headers(&mut self, from: &str, to: &str) -> Result<Vec<String>, Fail> {
        let i = self.at(from);
        if self.cut && i > 0 {
            return Ok(vec![from.to_string()]);
        }
        Ok(self.ids[i..(self.at(to) + 1).min(i + 512)].to_vec())
    }

    fn collect(&mut self, what: Collect<'_>, _channel: &str, _era: &str) -> Result<PostsDoc, Fail> {
        let posts = match what {
            Collect::Ids(ids) => {
                self.block_ids = Some(ids.to_vec());
                self.fx
                    .doc
                    .posts
                    .iter()
                    .filter(|p| ids.contains(&p.l1_block_id))
                    .map(|p| Post {
                        l1_final_when_read: false,
                        ..p.clone()
                    })
                    .collect()
            }
            Collect::Slots(lo, hi) => {
                self.slots.push((lo, hi));
                self.fx
                    .doc
                    .posts
                    .iter()
                    .filter(|p| {
                        (lo..=hi).contains(&p.l1_slot) && !self.drop.is_some_and(|(a, b)| (a..=b).contains(&p.l1_slot))
                    })
                    .map(|p| Post {
                        l1_final_when_read: true,
                        ..p.clone()
                    })
                    .collect()
            }
        };
        Ok(PostsDoc {
            posts,
            gets: Vec::new(),
            read: None,
            ..self.fx.doc.clone()
        })
    }
}

fn tmp(label: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("lez_op_agree_{label}_{}_{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn counts_of(v: &Value) -> BTreeMap<String, u64> {
    v.as_object()
        .unwrap()
        .iter()
        .map(|(k, n)| (k.clone(), n.as_u64().unwrap()))
        .collect()
}

fn evidence_in(dir: &Path) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().into_string().unwrap();
            if n.starts_with("evidence-") {
                m.insert(n, std::fs::read_to_string(e.path()).unwrap());
            }
        }
    }
    m
}

fn run_check(fx: &Fixture, c: &Value) -> Result<(), String> {
    let name = c["name"].as_str().unwrap();
    let dir = tmp("check");
    let out = dir.join("out");
    let stop = AtomicBool::new(false);
    let fake = FakeGate::new(&c["gate"], fx);
    let g = Gate::open(
        &fake,
        abi::bare(c["gate"]["gate"].as_str().unwrap()).as_str(),
        Finality::BelowLatest(0),
        Duration::ZERO,
        &stop,
    )
    .map_err(|e| format!("{name}: {e}"))?;
    let args = CheckArgs {
        gate: &g,
        now: c["now"].as_i64().unwrap(),
        submit_tx: c["submit_tx"].as_str().map(str::to_string),
        lookback: c["lookback"].as_u64().unwrap(),
        out: &out,
    };
    let source = &c["source"];
    let mut node;
    let src = if source["kind"] == "node" {
        node = FakeNode::new(fx, source);
        let slots = source["slots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s[0].as_u64().unwrap(), s[1].as_u64().unwrap()))
            .collect();
        Source::Node { l1: &mut node, slots }
    } else {
        Source::Docs(fx.docs(source))
    };
    let got = check(&args, src).map_err(|_| format!("{name}: stopped"))?;
    let e = &c["expect"];
    let text = got.text.replace(&out.display().to_string(), "<OUT>");
    let want = translate(e["text"].as_str().unwrap());
    let mut errs = Vec::new();
    if i64::from(got.rc) != e["rc"].as_i64().unwrap() {
        errs.push(format!("rc {} != {}", got.rc, e["rc"]));
    }
    if text != want {
        errs.push(format!("text:\n--- module\n{text}\n--- python\n{want}"));
    }
    let ev = evidence_in(&out);
    let want_ev: BTreeMap<String, String> = serde_json::from_value(e["evidence"].clone()).unwrap();
    if ev != want_ev {
        errs.push(format!("evidence {:?} != {:?}", ev.keys(), want_ev.keys()));
    }
    if fake.counts() != counts_of(&e["calls"]) {
        errs.push(format!("calls {:?} != {:?}", fake.counts(), counts_of(&e["calls"])));
    }
    // after a node read (minutes) the final block is read again before the gate reads that follow it
    let order = fake.order.borrow();
    if source["kind"] == "node" {
        if let Some(d) = order.iter().rposition(|c| c == abi::SEL_DISPUTE) {
            let era = order.iter().position(|c| c == abi::SEL_ERA).unwrap();
            if !order[era..d].iter().any(|c| c == "head") {
                errs.push(format!(
                    "no fresh final block between the node read and dispute(): {order:?}"
                ));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    if errs.is_empty() {
        Ok(())
    } else {
        Err(format!("{name}: {}", errs.join("; ")))
    }
}

fn norm_status(v: &Value, w: &Path) -> Value {
    serde_json::from_str(&v.to_string().replace(&w.display().to_string(), "<W>")).unwrap()
}

fn run_watch(fx: &Fixture, c: &Value) -> Result<(), String> {
    let name = c["name"].as_str().unwrap();
    let dir = tmp("watch");
    let w = dir.join("W");
    let stop = AtomicBool::new(false);
    let mut errs = Vec::new();
    for (k, s) in c["steps"].as_array().unwrap().iter().enumerate() {
        if let Some(ss) = s.get("set_start") {
            watch::set_start(&w, ss["msg"].as_str().unwrap(), ss["slot"].as_u64().unwrap()).unwrap();
            continue;
        }
        let t = &s["tick"];
        let cfg = WatchConfig {
            gate: t["gate"]["gate"].as_str().unwrap().to_string(),
            node_url: "http://node".to_string(),
            start_slot: t["start_slot"].as_u64(),
            start_msg: None,
            page_hours: 6.0,
            stale_hours: 36.0,
            lookback_blocks: 9000,
            eth_finality: Finality::BelowLatest(0),
        };
        let fake = FakeGate::new(&t["gate"], fx);
        let mut node = FakeNode::new(fx, &t["source"]);
        let src = if t["source"]["kind"] == "node" {
            TickSource::Node(&mut node)
        } else {
            TickSource::Docs(fx.docs(&t["source"]))
        };
        let r = watch::tick(&w, &cfg, &fake, src, t["now"].as_i64().unwrap(), &stop, Duration::ZERO)
            .map_err(|_| format!("{name}: stopped"))?;
        let e = &t["expect"];
        let at = format!("{name} tick {k}");
        let rc = match r.level {
            Level::Ok => 0,
            Level::Warn => 1,
            Level::Page => 2,
        };
        if rc != e["rc"].as_i64().unwrap() || r.level.as_str() != e["level"].as_str().unwrap() {
            errs.push(format!("{at}: level {} != {}", r.level.as_str(), e["level"]));
        }
        let line = r.line.replace(&w.display().to_string(), "<W>");
        let want = translate(e["line"].as_str().unwrap());
        if line != want {
            errs.push(format!("{at}: line\n--- module\n{line}\n--- python\n{want}"));
        }
        let mut want_status = e["status"].clone();
        want_status["line"] = json!(want);
        let status = norm_status(&r.status, &w);
        if status != want_status {
            errs.push(format!("{at}: status\n--- module\n{status}\n--- python\n{want_status}"));
        }
        if r.alert != e["alert"].as_bool().unwrap() {
            errs.push(format!("{at}: alert {} != {}", r.alert, e["alert"]));
        }
        let st = watch::load_state(&w);
        let want_anchors: BTreeMap<String, u64> = serde_json::from_value(e["anchors"].clone()).unwrap();
        if st.anchors != want_anchors {
            errs.push(format!("{at}: anchors {:?} != {want_anchors:?}", st.anchors));
        }
        if fake.counts() != counts_of(&e["calls"]) {
            errs.push(format!(
                "{at}: calls {:?} != {:?}",
                fake.counts(),
                counts_of(&e["calls"])
            ));
        }
        let digest = e["status"]["digest"].as_str().map(abi::bare);
        let tx = digest
            .as_ref()
            .and_then(|d| st.digests.get(d))
            .and_then(|r| r.submit_tx.clone());
        if tx.as_deref() != e["submit_tx"].as_str() {
            errs.push(format!("{at}: submit_tx {tx:?} != {}", e["submit_tx"]));
        }
        let runs = digest
            .map(|d| {
                std::fs::read_dir(w.join("runs").join(abi::short(&d)))
                    .map(|r| r.count())
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        if runs as u64 != e["runs"].as_u64().unwrap() {
            errs.push(format!("{at}: runs {runs} != {}", e["runs"]));
        }
        let slots: Vec<(u64, u64)> = serde_json::from_value(e["slots"].clone()).unwrap();
        if node.slots != slots {
            errs.push(format!("{at}: slots {:?} != {slots:?}", node.slots));
        }
        let read = node.block_ids.as_ref().is_some_and(|b| !b.is_empty());
        if read != e["node_read"].as_bool().unwrap() {
            errs.push(format!("{at}: node read {read} != {}", e["node_read"]));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("\n"))
    }
}

#[test]
fn the_module_agrees_with_the_python_on_every_case() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/outbound_watch/agreement.json");
    let a: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let fx = fixture(&a["blobs"]);
    let cases = a["cases"].as_array().unwrap();
    assert!(cases.len() >= 40, "{} cases", cases.len());
    let mut fails = Vec::new();
    let (mut checks, mut ticks) = (0, 0);
    for c in cases {
        let r = if c["kind"] == "check" {
            checks += 1;
            run_check(&fx, c)
        } else {
            ticks += 1;
            run_watch(&fx, c)
        };
        if let Err(e) = r {
            fails.push(e);
        }
    }
    assert!(
        fails.is_empty(),
        "{} of {} cases differ:\n\n{}",
        fails.len(),
        cases.len(),
        fails.join("\n\n")
    );
    assert!(checks >= 30 && ticks >= 15, "{checks} check cases, {ticks} watch cases");
    eprintln!("agreement: {checks} check cases and {ticks} watch cases agree with the Python");
}
