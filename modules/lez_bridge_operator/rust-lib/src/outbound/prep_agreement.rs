//! The module's prep must agree with the Python: every case of `deploy/test_l1sig_update_prep.py` (the pick, the
//! windows, the prep's main on posts files and on a node) and the prep on the REAL posts with the real
//! `l1sig-witness`, recorded by `testdata/outbound_prep/make-agreement.py` from the Python itself
//! (`agreement.json`) and replayed here on `outbound::pick`. Same exit code, stdout, stderr, files, `w.json` and
//! `pick.json` bytes, `w.bin` (SHA-256) and merged posts. The only differences allowed are in [`TRANSLATE`].

use super::encode::Post;
use super::node::{Collect, NodeInfo, PostsDoc, L1};
use super::pick::{self, PostsSource, PrepArgs};
use super::tests::read_json;
use super::Fail;
use serde_json::Value;
use std::path::{Path, PathBuf};

const TABLE: &str = "modules/lez_bridge_operator/rust-lib/testdata/outbound_prep/agreement.json";
pub(super) const POSTS: &str = "deploy/testdata/l1sig-watch/posts-24740-24781.json";

/// Python text -> the module's, where the Python's text is an accident of its code.
const TRANSLATE: &[(&str, &str)] = &[(
    "TypeError: 'NoneType' object does not support item assignment",
    "TypeError: no posts documents to merge (no final window to read)",
)];

fn translate(s: &str) -> String {
    let mut s = s.to_string();
    for (a, b) in TRANSLATE {
        s = s.replace(a, b);
    }
    s
}

pub(super) fn table() -> Value {
    read_json(TABLE)
}

fn opt_u64(v: &Value) -> Option<u64> {
    v.as_u64()
}

fn ranges(v: &Value) -> Vec<(u64, u64)> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| (r[0].as_u64().unwrap(), r[1].as_u64().unwrap()))
        .collect()
}

fn ids(ps: &[Post]) -> Vec<u64> {
    ps.iter().map(|p| p.lez_block_id.unwrap()).collect()
}

#[test]
fn the_pick_agrees_with_the_python_in_every_case() {
    let t = table();
    let cases = t["pick"].as_array().unwrap();
    assert_eq!(cases.len(), 23);
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let posts: Vec<Post> = serde_json::from_value(c["posts"].clone()).unwrap();
        let keys: Vec<String> = serde_json::from_value(c["keys"].clone()).unwrap();
        let fr = (!c["final_ranges"].is_null()).then(|| ranges(&c["final_ranges"]));
        let configs = c["configs"].as_array().unwrap().clone();
        let got = pick::pick(
            &posts,
            &keys,
            c["threshold"].as_u64().unwrap() as usize,
            c["lib"].as_u64().unwrap(),
            c["first"].as_u64().unwrap(),
            opt_u64(&c["cover"]),
            c["checkpoint_msg"].as_str(),
            fr.as_deref(),
            &configs,
        );
        let w = &c["want"];
        match got {
            Ok(p) => {
                assert!(w.get("refuse").is_none(), "{name}: picked where the Python refused: {w}");
                assert_eq!(p.anchor.lez_block_id, w["anchor"].as_u64(), "{name}");
                assert_eq!(ids(&p.signers), serde_json::from_value::<Vec<u64>>(w["signers"].clone()).unwrap(), "{name}");
                assert_eq!(ids(&p.run), serde_json::from_value::<Vec<u64>>(w["run"].clone()).unwrap(), "{name}");
            }
            Err(pick::Refuse(e)) => assert_eq!(Some(e.as_str()), w["refuse"].as_str(), "{name}"),
        }
    }
}

#[test]
fn the_windows_agree_with_the_python() {
    let t = table();
    for c in t["windows"].as_array().unwrap() {
        let slots: Vec<(u64, u64)> = c["slots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let (a, b) = s.as_str().unwrap().split_once(':').unwrap();
                (a.parse().unwrap(), b.parse().unwrap())
            })
            .collect();
        let got = pick::windows_to(&slots, c["lib"].as_u64().unwrap(), pick::WINDOW);
        assert_eq!(got, ranges(&c["want"]), "{c}");
    }
}

/// A recorded posts document as the module reads one (the Python tests' anomalies are dicts; collect's, strings).
pub(super) fn posts_doc(v: &Value) -> PostsDoc {
    let mut v = if v.as_str() == Some("<REAL POSTS>") { read_json(POSTS) } else { v.clone() };
    if let Some(a) = v.get_mut("anomalies").and_then(Value::as_array_mut) {
        for x in a.iter_mut() {
            if !x.is_string() {
                *x = Value::String(x.to_string());
            }
        }
    }
    serde_json::from_value(v).unwrap()
}

fn sha(p: &Path) -> String {
    super::abi::hex(&l1sig_core::sha256(&[&std::fs::read(p).unwrap()]))
}

/// The prep's outputs against the recording: files, w.json and pick.json bytes, w.bin's hash, the merged posts.
fn check_outputs(name: &str, out: &Path, w: &Value) {
    let mut files: Vec<String> = std::fs::read_dir(out)
        .map(|d| d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    files.sort();
    assert_eq!(files, serde_json::from_value::<Vec<String>>(w["files"].clone()).unwrap(), "{name}: files");
    for n in ["w.json", "pick.json"] {
        if let Some(s) = w.get(n).and_then(Value::as_str) {
            assert_eq!(std::fs::read_to_string(out.join(n)).unwrap(), s, "{name}: {n}");
        }
        if let Some(h) = w.get(format!("{n} sha256")).and_then(Value::as_str) {
            assert_eq!(sha(&out.join(n)), h, "{name}: {n} sha256");
        }
    }
    if let Some(h) = w.get("w.bin sha256").and_then(Value::as_str) {
        assert_eq!(sha(&out.join("w.bin")), h, "{name}: w.bin sha256");
    }
    if let Some(m) = w.get("posts.json") {
        let got: Value = serde_json::from_str(&std::fs::read_to_string(out.join("posts.json")).unwrap()).unwrap();
        let got = if m["posts"].as_array().unwrap().first().is_some_and(Value::is_string) {
            let mut g = got.clone();
            g["posts"] = g["posts"].as_array().unwrap().iter().map(|p| p["msg_id"].clone()).collect();
            g
        } else {
            // the Python's synthetic posts lack two fields collect writes; the module writes them as their defaults
            let mut g = got.clone();
            for (gp, wp) in g["posts"].as_array_mut().unwrap().iter_mut().zip(m["posts"].as_array().unwrap()) {
                for k in ["lez_block_len", "signer_index"] {
                    if wp.get(k).is_none() {
                        gp.as_object_mut().unwrap().remove(k);
                    }
                }
            }
            g
        };
        assert_eq!(&got, m, "{name}: posts.json");
    }
}

pub(super) fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("op-prep-agree-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn the_prep_agrees_with_the_python_on_posts_files_and_the_real_posts() {
    let t = table();
    let cases = t["main"].as_array().unwrap();
    assert_eq!(cases.len(), 15);
    let d = tmp("main");
    for (i, c) in cases.iter().enumerate() {
        let name = c["name"].as_str().unwrap();
        let out = d.join(format!("out-{i}"));
        std::fs::create_dir_all(&out).unwrap();
        for n in c["pre"].as_array().unwrap() {
            std::fs::write(out.join(n.as_str().unwrap()), "old").unwrap();
        }
        let docs: Vec<(String, PostsDoc)> = c["docs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| (format!("<D>/{}", x[0].as_str().unwrap()), posts_doc(&x[1])))
            .collect();
        let a = PrepArgs {
            first: c["first"].as_u64().unwrap(),
            checkpoint_msg: c["checkpoint_msg"].as_str().map(str::to_string),
            cover: opt_u64(&c["cover"]),
            out: out.clone(),
            check: c["check"].as_bool().unwrap(),
        };
        let lib = c["lib"].as_u64().unwrap();
        let got = pick::prep_main(&a, PostsSource::Docs { docs, lib }).expect("not stopped");
        let w = &c["want"];
        let o = out.display().to_string();
        assert_eq!(i64::from(got.rc), w["rc"].as_i64().unwrap(), "{name}: {}", got.stderr);
        assert_eq!(got.stdout.replace(&o, "<OUT>"), w["stdout"].as_str().unwrap(), "{name}: stdout");
        assert_eq!(got.stderr.replace(&o, "<OUT>"), translate(w["stderr"].as_str().unwrap()), "{name}: stderr");
        check_outputs(name, &out, w);
        if name == "real posts" && c["check"].as_bool().unwrap() {
            let p = got.pick.unwrap();
            assert_eq!((p.anchor, p.signers.as_slice()), (24750, &[24751, 24752, 24766, 24781][..]));
            assert!(p.check.starts_with("endorsers 4 of committee threshold 4"), "{}", p.check);
        }
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// The node, as recorded: its LIB, and per window the synthetic posts in it (the Python test's fake collect).
struct RecordedNode {
    lib: u64,
    posts: Vec<Value>,
    doc: Value,
    windows: Vec<(u64, u64)>,
}

impl L1 for RecordedNode {
    fn info(&mut self) -> Result<NodeInfo, Fail> {
        Ok(NodeInfo { tip: "t".into(), lib: "l".into(), slot: self.lib + 10, lib_slot: self.lib })
    }
    fn headers(&mut self, _: &str, _: &str) -> Result<Vec<String>, Fail> {
        unreachable!("the prep reads no headers")
    }
    fn collect(&mut self, what: Collect<'_>, channel: &str, era: &str) -> Result<PostsDoc, Fail> {
        let Collect::Slots(lo, hi) = what else { unreachable!("the prep reads final windows only") };
        assert_eq!((channel, era), ("04".repeat(32).as_str(), "c0".repeat(32).as_str()));
        self.windows.push((lo, hi));
        let mut d = self.doc.clone();
        d["posts"] = self
            .posts
            .iter()
            .filter(|p| (lo..=hi).contains(&p["l1_slot"].as_u64().unwrap()))
            .cloned()
            .collect();
        d["gets"] = serde_json::json!([format!("/cryptarchia/blocks?slot_from={lo}&slot_to={hi}")]);
        Ok(posts_doc(&d))
    }
}

#[test]
fn the_prep_agrees_with_the_python_on_a_node() {
    let t = table();
    let d = tmp("node");
    for (i, c) in t["node"].as_array().unwrap().iter().enumerate() {
        let name = c["slots"].as_str().unwrap();
        let (a, b) = name.split_once(':').unwrap();
        let mut node = RecordedNode {
            lib: c["lib"].as_u64().unwrap(),
            posts: c["posts"].as_array().unwrap().clone(),
            doc: c["doc"].clone(),
            windows: Vec::new(),
        };
        let out = d.join(format!("n-{i}"));
        let args = PrepArgs { first: 100, checkpoint_msg: None, cover: Some(102), out: out.clone(), check: false };
        let src = PostsSource::Node {
            l1: &mut node,
            slots: vec![(a.parse().unwrap(), b.parse().unwrap())],
            channel: "04".repeat(32),
            era: "c0".repeat(32),
        };
        let got = pick::prep_main(&args, src).expect("not stopped");
        let w = &c["want"];
        assert_eq!(node.windows, ranges(&c["windows"]), "{name}: windows");
        assert_eq!(i64::from(got.rc), w["rc"].as_i64().unwrap(), "{name}: {}", got.stderr);
        let o = out.display().to_string();
        assert_eq!(got.stdout.replace(&o, "<OUT>"), w["stdout"].as_str().unwrap(), "{name}: stdout");
        assert_eq!(got.stderr, translate(w["stderr"].as_str().unwrap()), "{name}: stderr");
        check_outputs(name, &out, w);
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// A stop during the node read ends the prep with nothing to report.
#[test]
fn a_stop_during_the_node_read_reports_nothing() {
    struct Stopping;
    impl L1 for Stopping {
        fn info(&mut self) -> Result<NodeInfo, Fail> {
            Ok(NodeInfo { tip: "t".into(), lib: "l".into(), slot: 2000, lib_slot: 1500 })
        }
        fn headers(&mut self, _: &str, _: &str) -> Result<Vec<String>, Fail> {
            unreachable!()
        }
        fn collect(&mut self, _: Collect<'_>, _: &str, _: &str) -> Result<PostsDoc, Fail> {
            Err(Fail::Stopped)
        }
    }
    let d = tmp("stop");
    let args = PrepArgs { first: 100, checkpoint_msg: None, cover: None, out: d.join("o"), check: false };
    let mut l1 = Stopping;
    let src = PostsSource::Node { l1: &mut l1, slots: vec![(900, 1000)], channel: "04".repeat(32), era: "c0".repeat(32) };
    assert!(pick::prep_main(&args, src).is_none());
    let _ = std::fs::remove_dir_all(&d);
}

// ---- the prep tick: deploy/test_l1sig_updater.py's cases ----

use super::gate::{Finality, GateRpc};
use super::prep::{self, Genesis, LezBlocks, PrepConfig, PrepPosts, StepEnd, Steps};
use super::watch::Level;
use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The tests' Gate, as recorded: its answer to each call, by contract and selector.
pub(super) struct RecordedGate {
    pub(super) vault: String,
    pub(super) answers: Value,
}

impl GateRpc for RecordedGate {
    fn raw_rpc(&self, method: &str, params_json: &str, _timeout: Duration) -> Result<String, String> {
        let p: Value = serde_json::from_str(params_json).unwrap();
        let result = match method {
            "eth_blockNumber" => Value::String(format!("{:#x}", 9_000_000)),
            "eth_call" => {
                let to = p[0]["to"].as_str().unwrap();
                let sel = &p[0]["data"].as_str().unwrap()[2..10];
                let who = if to.eq_ignore_ascii_case(&self.vault) { "vault" } else { "gate" };
                self.answers[format!("{who}|{sel}")].clone()
            }
            m => panic!("the prep made a {m} call"),
        };
        assert!(result.is_string(), "{method} {params_json}: not recorded");
        Ok(serde_json::json!({"ok": true, "result": result}).to_string())
    }
}

/// deploy/test_l1sig_updater.py's FAKE (outbound_host and l1sig), in Rust: the same calls log, the same failures
/// (`fail-<name>`), the same files.
pub(super) struct FakeSteps {
    pub(super) fd: PathBuf,
    pub(super) calls: RefCell<Vec<String>>,
}

impl Steps for FakeSteps {
    fn check(&self, _bin: &Path) -> Result<(), String> {
        Ok(())
    }
    fn run(&mut self, argv: &[String], log: &Path, _timeout: Duration) -> Result<StepEnd, Fail> {
        let name = Path::new(&argv[0]).file_name().unwrap().to_string_lossy().into_owned();
        let args = &argv[1..];
        self.calls.borrow_mut().push(format!("{name} {}", args.join(" ")));
        let fd = &self.fd;
        let append = |s: &str| {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(log).unwrap();
            f.write_all(s.as_bytes()).unwrap();
        };
        if fd.join(format!("fail-{name}")).exists() {
            let out = format!("{name}: refused for the test\n");
            append(&out);
            return Ok(StepEnd::Exited { code: 1, output: out });
        }
        let opt = |k: &str| args[args.iter().position(|a| a == k).unwrap() + 1].clone();
        let vj = std::fs::read_to_string(fd.join("vj.hex")).unwrap().trim().to_string();
        if name == "host" && args[0] == "update" {
            let out = PathBuf::from(opt("--out"));
            std::fs::create_dir_all(&out).unwrap();
            let hj = std::fs::read_to_string(fd.join("hj.hex")).map(|s| s.trim().to_string()).unwrap_or(vj.clone());
            std::fs::write(out.join("journal.hex"), hj).unwrap();
            std::fs::write(out.join("next-state.bin"), format!("next state after {}", opt("--to"))).unwrap();
        } else if name == "l1sig" {
            let out = PathBuf::from(opt("--out"));
            std::fs::create_dir_all(&out).unwrap();
            std::fs::write(out.join("vault-journal.hex"), &vj).unwrap();
            let mut tail: Vec<String> =
                serde_json::from_str(&std::fs::read_to_string(fd.join("tail.json")).unwrap()).unwrap();
            tail[7] = format!("{:064x}", opt("--to").parse::<u64>().unwrap());
            std::fs::write(out.join("journal.hex"), format!("{vj}{}", tail.concat())).unwrap();
            std::fs::write(out.join("run.txt"), "[(1,0x00)]").unwrap();
        }
        Ok(StepEnd::Exited { code: 0, output: String::new() })
    }
}

/// LEZ blocks as the stand-in sequencer serves them.
#[derive(Default)]
pub(super) struct FakeLez {
    pub(super) reads: Vec<u64>,
}

impl LezBlocks for FakeLez {
    fn get_block(&mut self, id: u64) -> Result<Vec<u8>, Fail> {
        self.reads.push(id);
        Ok(format!("block {id}").into_bytes())
    }
}

/// The tests' node at 127.0.0.1:1: nothing listens there.
struct DeadNode;

impl L1 for DeadNode {
    fn info(&mut self) -> Result<NodeInfo, Fail> {
        Err(Fail::error("URLError", "connection refused (stand-in)"))
    }
    fn headers(&mut self, _: &str, _: &str) -> Result<Vec<String>, Fail> {
        unreachable!()
    }
    fn collect(&mut self, _: Collect<'_>, _: &str, _: &str) -> Result<PostsDoc, Fail> {
        unreachable!()
    }
}

/// Python text -> the module's, for the tick: the command line the Python names, the steps' `--rpc` (the module
/// reads the LEZ blocks itself), and the prep run as a subprocess (in process here).
const TICK_TRANSLATE: &[(&str, &str)] = &[
    ("<PY> -I failed", "l1sig-update-prep failed"),
    ("set-genesis for the first update", "configure jobs.outbound_prep.genesis for the first update"),
    ("set-genesis --msg 0x", "configure jobs.outbound_prep.start_msg {\"msg\": \"0x"),
    (" --slot <its slot>, or --start-slot", "\", \"slot\": <its slot>}, or start_slot"),
    (" --rpc http://lez", ""),
];

fn tick_translate(s: &str) -> String {
    let mut s = s.to_string();
    for (a, b) in TICK_TRANSLATE {
        s = s.replace(a, b);
    }
    s
}

fn translate_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(tick_translate(s)),
        Value::Array(a) => Value::Array(a.iter().map(translate_value).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), translate_value(x))).collect()),
        x => x.clone(),
    }
}

fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, d: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.push(p.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

/// The files both sides leave, but the Python's flock file and the block cache (the module's LEZ reads fill it;
/// the tests' fake scan leaves it empty).
fn shared(t: Vec<String>) -> Vec<String> {
    t.into_iter().filter(|x| x != "lock" && !x.starts_with("blocks/")).collect()
}

#[test]
fn the_prep_tick_agrees_with_the_python_in_every_updater_case() {
    let t = table();
    let fakes = &t["fakes"];
    let gates = &t["gates"];
    let real = posts_doc(&Value::String("<REAL POSTS>".into()));
    let posts_path = super::tests::repo().join(POSTS).display().to_string();
    let cases = t["updater"].as_array().unwrap();
    assert_eq!(cases.len(), 10);
    let mut preps = 0;
    for (ci, c) in cases.iter().enumerate() {
        let name = c["name"].as_str().unwrap();
        let d = tmp(&format!("tick{ci}"));
        let (u, fd, w) = (d.join("U"), d.join("fakes"), d.join("W"));
        std::fs::create_dir_all(&fd).unwrap();
        std::fs::write(fd.join("vj.hex"), fakes["vj.hex"].as_str().unwrap()).unwrap();
        std::fs::write(fd.join("tail.json"), fakes["tail.json"].as_str().unwrap()).unwrap();
        let state0 = d.join("state0.bin");
        std::fs::write(&state0, fakes["state0"].as_str().unwrap()).unwrap();
        let ct = fakes["ct"].as_u64().unwrap();
        let now = fakes["now"].as_i64().unwrap();
        let mut cfg = PrepConfig {
            gate: gates["gate"].as_str().unwrap().to_string(),
            node_url: "http://127.0.0.1:1".into(),
            lez_rpc: "http://lez".into(),
            outbound_host: fd.join("host"),
            l1sig: fd.join("l1sig"),
            elf: None,
            genesis: None,
            start_msg: None,
            start_slot: None,
            cover: None,
            min_hours: 0.0,
            step_timeout: prep::STEP_TIMEOUT,
            finality: Finality::BelowLatest(0),
            watch_dir: None,
            rpc_pause: Duration::ZERO,
        };
        let mut steps = FakeSteps { fd: fd.clone(), calls: RefCell::new(Vec::new()) };
        let mut lez = FakeLez::default();
        let stop = AtomicBool::new(false);
        let us = u.display().to_string();
        let norm = |s: &str| s.replace(&us, "<U>");
        for (si, s) in c["steps"].as_array().unwrap().iter().enumerate() {
            match s["do"].as_str().unwrap() {
                "genesis" => cfg.genesis = Some(Genesis { tip: ct, state: state0.clone(), blocks: None }),
                "write" => {
                    std::fs::write(fd.join(s["file"].as_str().unwrap()), s["text"].as_str().unwrap()).unwrap()
                }
                "watch" => {
                    std::fs::create_dir_all(&w).unwrap();
                    std::fs::write(w.join("state.json"), serde_json::json!({"anchors": s["anchors"]}).to_string())
                        .unwrap();
                }
                "prep" => {
                    preps += 1;
                    let at = format!("{name}, step {si}");
                    cfg.elf = s["elf"].as_str().map(PathBuf::from);
                    cfg.watch_dir = s["watch_dir"].as_bool().unwrap().then(|| w.clone());
                    let gate = RecordedGate {
                        vault: gates["vault"].as_str().unwrap().to_string(),
                        answers: gates["answers"][s["gate"].as_str().unwrap()].clone(),
                    };
                    let mut dead = DeadNode;
                    let node = s["src"].as_str() == Some("node");
                    let posts = if node {
                        PrepPosts::Node(&mut dead)
                    } else {
                        PrepPosts::Docs { docs: vec![(posts_path.clone(), real.clone())], lib: s["src"].as_u64().unwrap() }
                    };
                    let before = steps.calls.borrow().len();
                    let got = prep::tick(&u, &cfg, &gate, posts, &mut lez, &mut steps, &stop, now).expect("not stopped");
                    let want = &s["want"];
                    let rc = match got.level {
                        Level::Ok => 0,
                        Level::Warn => 1,
                        Level::Page => 2,
                    };
                    assert_eq!(rc, want["rc"].as_i64().unwrap(), "{at}: {}", got.line);
                    let out = norm(&format!("{}: {}\n", got.level.as_str(), got.line));
                    let wout = tick_translate(want["out"].as_str().unwrap());
                    if node && cfg.watch_dir.is_some() {
                        // the dead node's own error text is the stand-in's
                        let cut = wout.find("ERROR: ").unwrap() + "ERROR: ".len();
                        assert_eq!(&out[..cut], &wout[..cut], "{at}");
                    } else {
                        assert_eq!(out, wout, "{at}");
                    }
                    let calls: Vec<String> = steps.calls.borrow()[before..].iter().map(|x| norm(x)).collect();
                    let wcalls: Vec<String> =
                        want["calls"].as_array().unwrap().iter().map(|x| tick_translate(x.as_str().unwrap())).collect();
                    assert_eq!(calls, wcalls, "{at}: calls");
                    let wtree: Vec<String> =
                        want["tree"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
                    assert_eq!(shared(tree(&u)), shared(wtree), "{at}: files");
                    for f in ["status.json", "state.json"] {
                        let got: Value =
                            serde_json::from_str(&norm(&std::fs::read_to_string(u.join(f)).unwrap())).unwrap();
                        let want = translate_value(&want[f]);
                        if node && cfg.watch_dir.is_some() && f == "status.json" {
                            assert_eq!(got["level"], want["level"], "{at}: {f}");
                        } else {
                            assert_eq!(got, want, "{at}: {f}");
                        }
                    }
                    assert_eq!(std::fs::read_to_string(u.join("alarm")).unwrap(), want["alarm"].as_str().unwrap());
                    let log = std::fs::read_to_string(u.join("updater.log")).unwrap();
                    let last = norm(log.lines().last().unwrap());
                    if !(node && cfg.watch_dir.is_some()) {
                        assert_eq!(last, tick_translate(want["log"].as_str().unwrap()), "{at}: updater.log");
                    }
                    for (r, files) in want["ready"].as_object().unwrap() {
                        for (n, text) in files.as_object().unwrap() {
                            let p = u.join("ready").join(r).join(n);
                            let b = std::fs::read(&p).unwrap();
                            let got = if n == "w.bin" {
                                format!("sha256 {}", super::abi::hex(&l1sig_core::sha256(&[&b])))
                            } else {
                                norm(&String::from_utf8(b).unwrap())
                            };
                            assert_eq!(got, text.as_str().unwrap(), "{at}: ready/{r}/{n}");
                        }
                    }
                    for (n, text) in want["states"].as_object().unwrap() {
                        let b = std::fs::read(u.join("states").join(n)).unwrap();
                        assert_eq!(String::from_utf8_lossy(&b), text.as_str().unwrap(), "{at}: states/{n}");
                    }
                    if let Some(wl) = want["prep_log"].as_str() {
                        let latest = tree(&u.join("prep")).into_iter().rfind(|x| x.ends_with("/prep.log")).unwrap();
                        let gl = norm(&std::fs::read_to_string(u.join("prep").join(latest)).unwrap());
                        let (gh, gb) = gl.split_once('\n').unwrap();
                        let (wh, wb) = wl.split_once('\n').unwrap();
                        if node {
                            assert!(gh.contains("--slots 6258600:6258600") && wh.contains("--slots 6258600:6258600"), "{at}: {gh}");
                        } else {
                            assert_eq!(gb, wb, "{at}: prep.log");
                        }
                    }
                    if rc == 1 && want["calls"].as_array().unwrap().len() == 3 {
                        // the LEZ blocks the scan covers, read once, by the module
                        let ids: Vec<u64> = (ct + 1..=24753).collect();
                        assert_eq!(lez.reads, ids, "{at}: LEZ reads");
                    }
                }
                other => panic!("{other}"),
            }
        }
        let _ = std::fs::remove_dir_all(&d);
    }
    assert_eq!(preps, 23);
}
