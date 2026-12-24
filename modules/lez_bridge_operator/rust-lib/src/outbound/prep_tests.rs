//! outbound_prep's own behaviour beyond the Python's tests: the real step runner (child processes, timeouts,
//! stops), the binary check, the LEZ reader, a stopped tick, the genesis config, `min_hours`, the kept runs.

use super::gate::Finality;
use super::prep::{self, base64_decode, check_binary, Genesis, HttpLez, LezBlocks, PrepConfig, PrepPosts, ProcessSteps, StepEnd, Steps};
use super::prep_agreement::{posts_doc, table, tmp, FakeLez, FakeSteps, RecordedGate, POSTS};
use super::watch::Level;
use super::Fail;
use serde_json::Value;
use std::cell::RefCell;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn script(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

fn alive(pid: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { kill(pid, 0) == 0 }
}

fn wait_gone(pid: i32) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(2) {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn read_pid(p: &Path) -> i32 {
    let t = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(p) {
            if let Ok(n) = s.trim().parse() {
                return n;
            }
        }
        assert!(t.elapsed() < Duration::from_secs(5), "no pid in {}", p.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_step_runs_as_a_child_with_its_output_in_the_log() {
    let d = tmp("steps-run");
    let bin = script(&d, "host", "echo \"out $1 $2\"; echo err >&2; exit 3", 0o755);
    let log = d.join("scan.log");
    std::fs::write(&log, "$ host scan --dir x\n").unwrap();
    let stop = AtomicBool::new(false);
    let mut s = ProcessSteps { stop: &stop };
    assert_eq!(s.check(&bin), Ok(()));
    let argv = vec![bin.display().to_string(), "scan".into(), "--dir x".into()];
    let StepEnd::Exited { code, output } = s.run(&argv, &log, Duration::from_secs(20)).unwrap() else {
        panic!("timed out")
    };
    assert_eq!(code, 3);
    assert!(output.contains("out scan --dir x") && output.contains("err"), "{output}"); // one argument, no shell
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.starts_with("$ host scan --dir x\nout scan --dir x\n"), "{text}");
    let ok = script(&d, "ok", "exit 0", 0o755);
    assert!(matches!(
        s.run(&[ok.display().to_string()], &log, Duration::from_secs(20)).unwrap(),
        StepEnd::Exited { code: 0, .. }
    ));
    let gone = d.join("missing");
    assert!(matches!(s.run(&[gone.display().to_string()], &log, Duration::from_secs(5)), Err(Fail::Error { .. })));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_step_past_its_timeout_is_killed_with_its_children() {
    let d = tmp("steps-timeout");
    let pid = d.join("pid");
    let bin = script(&d, "l1sig", &format!("sleep 60 & echo $! > {}; wait", pid.display()), 0o755);
    let log = d.join("guest.log");
    std::fs::write(&log, "$ l1sig update\n").unwrap();
    let stop = AtomicBool::new(false);
    let mut s = ProcessSteps { stop: &stop };
    let t = Instant::now();
    let r = s.run(&[bin.display().to_string(), "update".into()], &log, Duration::from_millis(600)).unwrap();
    assert_eq!(r, StepEnd::TimedOut);
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(wait_gone(read_pid(&pid)), "the step's child outlived the timeout");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_stop_kills_a_running_step_within_a_second() {
    let d = tmp("steps-stop");
    let pid = d.join("pid");
    let bin = script(&d, "host", &format!("sleep 60 & echo $! > {}; wait", pid.display()), 0o755);
    let log = d.join("host.log");
    std::fs::write(&log, "$ host update\n").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let pid2 = pid.clone();
    let setter = std::thread::spawn(move || {
        read_pid(&pid2);
        s2.store(true, Ordering::SeqCst);
        Instant::now()
    });
    let mut s = ProcessSteps { stop: &stop };
    let r = s.run(&[bin.display().to_string(), "update".into()], &log, Duration::from_secs(600));
    let set_at = setter.join().unwrap();
    assert_eq!(r, Err(Fail::Stopped));
    assert!(set_at.elapsed() < Duration::from_secs(1), "the stop took {:?}", set_at.elapsed());
    assert!(wait_gone(read_pid(&pid)), "the step's child outlived the stop");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn only_a_private_executable_file_is_run() {
    let d = tmp("steps-check");
    assert!(check_binary(Path::new("host")).unwrap_err().contains("absolute"));
    assert!(check_binary(&d.join("missing")).is_err());
    assert!(check_binary(&d).unwrap_err().contains("regular file"));
    for (mode, ok) in [(0o755, true), (0o700, true), (0o500, true), (0o644, false), (0o775, false), (0o757, false)] {
        let p = script(&d, &format!("b{mode:o}"), "exit 0", mode);
        assert_eq!(check_binary(&p).is_ok(), ok, "mode {mode:o}: {:?}", check_binary(&p));
    }
    assert!(check_binary(&d.join("b775")).unwrap_err().contains("chmod go-w"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn base64_is_decoded_as_getblock_sends_it() {
    assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
    assert_eq!(base64_decode("aGVsbG8").unwrap(), b"hello");
    assert_eq!(base64_decode("AAEC/f7/").unwrap(), [0, 1, 2, 253, 254, 255]);
    assert_eq!(base64_decode("").unwrap(), b"");
    assert!(base64_decode("a").is_err());
    assert!(base64_decode("a$bc").is_err());
}

/// One JSON-RPC answer from a listener on 127.0.0.1, and the request it got.
fn serve_once(answer: &'static str) -> (String, std::thread::JoinHandle<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let h = std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&req).contains("\"params\"") || !req.ends_with(b"}") {
            let n = c.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            req.extend_from_slice(&buf[..n]);
        }
        write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{answer}", answer.len())
            .unwrap();
        String::from_utf8_lossy(&req).into_owned()
    });
    (url, h)
}

#[test]
fn the_lez_reader_posts_getblock_and_decodes_the_block() {
    let stop = AtomicBool::new(false);
    let (url, h) = serve_once(r#"{"jsonrpc":"2.0","id":1,"result":"aGVsbG8="}"#);
    let mut lez = HttpLez::new(&url, &stop);
    assert_eq!(lez.get_block(24740).unwrap(), b"hello");
    let req = h.join().unwrap();
    assert!(req.starts_with("POST / HTTP/1.1\r\n"), "{req}");
    assert!(req.contains("Content-Type: application/json"));
    assert!(req.contains(r#""method":"getBlock""#) && req.contains(r#""params":[24740]"#), "{req}");
    let (url, h) = serve_once(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"no block 9"}}"#);
    let e = HttpLez::new(&url, &stop).get_block(9).unwrap_err();
    h.join().unwrap();
    assert!(e.to_string().contains("getBlock") && e.to_string().contains("no block 9"), "{e}");
    stop.store(true, Ordering::SeqCst);
    assert_eq!(HttpLez::new("http://127.0.0.1:9", &stop).get_block(1), Err(Fail::Stopped));
}

/// A tick on the recorded gate and the real posts, as the agreement replays it.
struct Bench {
    d: PathBuf,
    u: PathBuf,
    cfg: PrepConfig,
    gate: RecordedGate,
    real: super::node::PostsDoc,
    steps: FakeSteps,
}

impl Bench {
    fn new(tag: &str) -> Bench {
        let t = table();
        let d = tmp(tag);
        let fd = d.join("fakes");
        std::fs::create_dir_all(&fd).unwrap();
        std::fs::write(fd.join("vj.hex"), t["fakes"]["vj.hex"].as_str().unwrap()).unwrap();
        std::fs::write(fd.join("tail.json"), t["fakes"]["tail.json"].as_str().unwrap()).unwrap();
        let state0 = d.join("state0.bin");
        std::fs::write(&state0, "genesis state").unwrap();
        let cfg = PrepConfig {
            gate: t["gates"]["gate"].as_str().unwrap().to_string(),
            node_url: "http://127.0.0.1:1".into(),
            lez_rpc: "http://lez".into(),
            outbound_host: fd.join("host"),
            l1sig: fd.join("l1sig"),
            elf: None,
            genesis: Some(Genesis { tip: 24739, state: state0, blocks: None }),
            start_msg: None,
            start_slot: None,
            cover: None,
            min_hours: 0.0,
            step_timeout: prep::STEP_TIMEOUT,
            finality: Finality::BelowLatest(0),
            watch_dir: None,
            rpc_pause: Duration::ZERO,
        };
        let gate = RecordedGate {
            vault: t["gates"]["vault"].as_str().unwrap().to_string(),
            answers: t["gates"]["answers"]["default"].clone(),
        };
        let real = posts_doc(&Value::String("<REAL POSTS>".into()));
        Bench { u: d.join("U"), d, cfg, gate, real, steps: FakeSteps { fd, calls: RefCell::new(Vec::new()) } }
    }

    fn tick_with(&mut self, steps: &mut dyn Steps, stop: &AtomicBool) -> Option<prep::TickOut> {
        let posts = PrepPosts::Docs {
            docs: vec![(super::tests::repo().join(POSTS).display().to_string(), self.real.clone())],
            lib: 6_261_700,
        };
        let mut lez = FakeLez::default();
        prep::tick(&self.u, &self.cfg, &self.gate, posts, &mut lez, steps, stop, 1_766_000_000)
    }

    fn tick(&mut self) -> prep::TickOut {
        let mut steps = FakeSteps { fd: self.steps.fd.clone(), calls: RefCell::new(Vec::new()) };
        let r = self.tick_with(&mut steps, &AtomicBool::new(false)).expect("not stopped");
        self.steps.calls.borrow_mut().extend(steps.calls.into_inner());
        r
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.d);
    }
}

/// Stops the tick when the guest step starts (as `stop` does while a step runs).
struct StopAtGuest<'a> {
    inner: FakeSteps,
    stop: &'a AtomicBool,
}

impl Steps for StopAtGuest<'_> {
    fn check(&self, b: &Path) -> Result<(), String> {
        self.inner.check(b)
    }
    fn run(&mut self, argv: &[String], log: &Path, t: Duration) -> Result<StepEnd, Fail> {
        if argv[1] == "update" && argv[0].ends_with("l1sig") {
            self.stop.store(true, Ordering::SeqCst);
            return Err(Fail::Stopped);
        }
        self.inner.run(argv, log, t)
    }
}

#[test]
fn a_tick_stopped_during_a_step_records_nothing() {
    let mut b = Bench::new("tick-stop");
    let stop = AtomicBool::new(false);
    let mut steps = StopAtGuest { inner: FakeSteps { fd: b.steps.fd.clone(), calls: RefCell::new(Vec::new()) }, stop: &stop };
    assert!(b.tick_with(&mut steps, &stop).is_none());
    for f in ["status.json", "alarm", "updater.log", "ready"] {
        assert!(!b.u.join(f).exists(), "{f} written by a stopped tick");
    }
    let runs: Vec<_> = std::fs::read_dir(b.u.join("prep")).unwrap().collect();
    assert!(runs.is_empty(), "the stopped tick's prep folder was kept");
    assert_eq!(steps.inner.calls.borrow().len(), 1, "only the scan ran");
    // the next tick prepares the update from the blocks already read
    let r = b.tick();
    assert_eq!(r.level, Level::Warn, "{}", r.line);
    assert!(b.u.join("ready/000000024750/NEXT.txt").exists());
}

#[test]
fn the_genesis_and_the_start_post_come_from_the_config() {
    let mut b = Bench::new("tick-genesis");
    let blocks = b.d.join("g-blocks");
    std::fs::create_dir_all(&blocks).unwrap();
    std::fs::write(blocks.join("block-24739.bin"), "genesis block").unwrap();
    std::fs::write(blocks.join("notes.txt"), "not a block").unwrap();
    b.cfg.genesis.as_mut().unwrap().blocks = Some(blocks);
    b.cfg.start_msg = Some(("0x".to_string() + &"ab".repeat(32), 6_258_600));
    // a state file already there is never replaced by the genesis one
    std::fs::create_dir_all(b.u.join("states")).unwrap();
    std::fs::write(b.u.join("states/24739.bin"), "kept").unwrap();
    let r = b.tick();
    assert_eq!(r.level, Level::Warn, "{}", r.line);
    assert_eq!(std::fs::read_to_string(b.u.join("states/24739.bin")).unwrap(), "kept");
    assert_eq!(std::fs::read_to_string(b.u.join("blocks/block-24739.bin")).unwrap(), "genesis block");
    assert!(!b.u.join("blocks/notes.txt").exists());
    let st = prep::load_state(&b.u);
    assert_eq!(st.anchors.get(&"ab".repeat(32)), Some(&6_258_600));
    assert_eq!(st.prepared_once, Some(true));
}

#[test]
fn min_hours_holds_the_next_update_after_one_was_prepared() {
    let mut b = Bench::new("tick-hours");
    b.cfg.min_hours = 24.0;
    std::fs::create_dir_all(&b.u).unwrap();
    let st = prep::PrepState {
        tip: Some(24739),
        tip_changed_at: Some(1_766_000_000 - 3 * 3600 - 5),
        prepared_once: Some(true),
        ..Default::default()
    };
    std::fs::write(b.u.join("state.json"), serde_json::to_string(&st).unwrap()).unwrap();
    let r = b.tick();
    assert_eq!((r.level, r.line.as_str()), (Level::Ok, "the checkpoint (LEZ 24739) moved 3 h ago: the next update waits for 24 h"));
    assert!(b.steps.calls.borrow().is_empty());
    b.cfg.min_hours = 1.5;
    assert_eq!(b.tick().level, Level::Warn);
}

#[test]
fn the_newest_eight_prep_runs_are_kept() {
    let mut b = Bench::new("tick-prune");
    for i in 0..10 {
        std::fs::create_dir_all(b.u.join(format!("prep/20250101T0000{i:02}Z"))).unwrap();
    }
    let r = b.tick();
    assert_eq!(r.level, Level::Warn, "{}", r.line);
    let mut runs: Vec<String> =
        std::fs::read_dir(b.u.join("prep")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    runs.sort();
    assert_eq!(runs.len(), prep::KEEP_RUNS);
    assert_eq!(runs.first().unwrap(), "20250101T000003Z");
    assert_eq!(runs.last().unwrap(), "20251217T193320Z"); // this tick's
}

#[test]
fn a_step_binary_that_is_not_private_pages_before_the_prep() {
    let mut b = Bench::new("tick-binary");
    let host = script(&b.d, "host", "exit 0", 0o777);
    b.cfg.outbound_host = host.clone();
    let stop = AtomicBool::new(false);
    let mut steps = ProcessSteps { stop: &stop };
    let r = b.tick_with(&mut steps, &stop).unwrap();
    assert_eq!(r.level, Level::Page);
    assert!(r.line.starts_with(&format!("the step binary {}: is writable by its group or others", host.display())), "{}", r.line);
    assert!(!b.u.join("prep").exists(), "the prep ran");
    assert!(r.alert);
    // a page again alerts again; the level is in the alarm file
    let r = b.tick_with(&mut steps, &stop).unwrap();
    assert!(r.alert);
    assert_eq!(std::fs::read_to_string(b.u.join("alarm")).unwrap(), "page\n");
}

#[test]
fn a_warn_alerts_once() {
    let mut b = Bench::new("tick-alert");
    assert!(b.tick().alert);
    let again = b.tick();
    assert_eq!(again.level, Level::Warn);
    assert!(!again.alert, "the same warn raised an alarm twice");
}
