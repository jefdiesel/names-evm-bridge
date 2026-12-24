// SPDX-License-Identifier: MIT OR Apache-2.0
//! The real `lc-follower` binary against loopback stand-ins: one HTTP server playing the LEZ
//! JSON-RPC, the beacon API and the execution RPC, and a stand-in `lez-bridge` script that "applies"
//! an update by telling that server to move the store. Covers what only the process shows: the
//! start-up reads, one send, the status file and `GET /status`, a clean exit on SIGTERM (a running
//! send finishes first), a second signal stopping the send, exit 3 under the balance floor,
//! `check` sending nothing, lc-handoff.sh's start guards (a missing network profile, the official
//! chain without one) and the CLI's argument order on this branch (`--network F` before `attest`,
//! the beacon as `--beacon`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lc_follower::codec::{self, SLOTS_PER_PERIOD};
use serde_json::{json, Value};

const PROGRAM: [u8; 32] = [7; 32];
const INSTANCE: [u8; 32] = [8; 32];
const GENESIS: u64 = 1_655_733_600;

struct World {
    slot: u64,
    finalized: u64,
    balance: u128,
    /// What `getZoneId` answers.
    zone: String,
}

/// The public Logos testnet's zone (`networks/logos-testnet.json`).
const OFFICIAL_ZONE: &str = "0x52a0e23142834d7fd34215a14622015982d3c0b2e5c0252a74addf9bb6671bcb";

fn store_bytes(slot: u64) -> Vec<u8> {
    let mut b = INSTANCE.to_vec();
    b.extend(11_155_111u64.to_le_bytes());
    b.extend(slot.to_le_bytes());
    b.extend(0u64.to_le_bytes());
    b.extend([0u8; 128]);
    b.extend([slot as u8; 32]);
    b.extend([0, 0]);
    b.extend([3u8; 32]);
    b.push(1);
    b.extend([4u8; 32]); // next committee known: a finality update is what is due
    b.extend(1u64.to_le_bytes());
    b
}

fn config_bytes() -> Vec<u8> {
    let mut b = 11_155_111u64.to_le_bytes().to_vec();
    b.extend([0u8; 32]);
    b.extend(GENESIS.to_le_bytes());
    b.extend(12u64.to_le_bytes());
    b.extend([0u8; 96]);
    b.extend([0u8; 32]);
    b.extend(342u16.to_le_bytes());
    b.extend([0u8; 32]);
    b
}

/// Serves until the test ends: `POST /` LEZ JSON-RPC and `eth_chainId`, `GET /eth/v1/beacon/
/// light_client/finality_update`, `POST /advance` (the stand-in CLI's "applied").
fn serve(w: Arc<Mutex<World>>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = format!("http://{}", l.local_addr().unwrap());
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { continue };
            let w = w.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap_or(0);
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).unwrap_or(());
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                let out = {
                    let mut w = w.lock().unwrap();
                    if path.ends_with("/finality_update") {
                        json!({"version": "gloas", "data": {"signature_slot": (w.finalized + 40).to_string(), "finalized_header": {"beacon": {"slot": w.finalized.to_string()}}}})
                    } else if path == "/advance" {
                        w.slot = w.finalized;
                        json!({"ok": true})
                    } else {
                        let p = &req["params"];
                        let result = match req["method"].as_str().unwrap_or("") {
                            "eth_chainId" => json!("0xaa36a7"),
                            "getZoneId" => json!(w.zone),
                            "getAccountBalance" => json!(w.balance.to_string()),
                            "getAccount" => {
                                let id = p[0].as_str().unwrap_or("");
                                let prog = codec::b58(&PROGRAM);
                                if id == codec::b58(&codec::store_address(&PROGRAM, &INSTANCE)) {
                                    json!({"data": {"actor_states": {prog: store_bytes(w.slot)}}})
                                } else if id == codec::b58(&codec::config_address(&PROGRAM, &INSTANCE)) {
                                    json!({"data": {"actor_states": {prog: config_bytes()}}})
                                } else {
                                    json!({"data": {"actor_states": {}}})
                                }
                            }
                            _ => Value::Null,
                        };
                        json!({"jsonrpc": "2.0", "id": 1, "result": result})
                    }
                };
                let text = out.to_string();
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
            });
        }
    });
    addr
}

struct Setup {
    dir: PathBuf,
    config: PathBuf,
    world: Arc<Mutex<World>>,
    status_port: u16,
}

/// `sleep_s`: how long the stand-in CLI takes before it "applies" the update.
fn setup(name: &str, balance: u128, sleep_s: u32) -> Setup {
    setup_with(name, balance, sleep_s, |_, _| {})
}

/// As `setup`, with `tweak(config, server_url)` changing the config before it is written.
fn setup_with(name: &str, balance: u128, sleep_s: u32, tweak: impl FnOnce(&mut Value, &str)) -> Setup {
    let dir = std::env::temp_dir().join(format!("lcf-bin-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now_slot = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - GENESIS) / 12;
    let slot = now_slot - now_slot % SLOTS_PER_PERIOD + 10; // early in the current period
    let world = Arc::new(Mutex::new(World { slot, finalized: slot + 64, balance, zone: format!("0x{}", "11".repeat(32)) }));
    let url = serve(world.clone());
    let cli = dir.join("lez-bridge");
    std::fs::write(
        &cli,
        format!(
            "#!/bin/sh\necho \"argv: $*\" >> '{d}/cli-calls'\necho \"env: $LEE_WALLET_HOME_DIR $LEZ_BRIDGE_SEQUENCER network=$LEZ_BRIDGE_NETWORK\" >> '{d}/cli-calls'\ncase \" $* \" in *' --beacon http://127.0.0.1:9 '*) echo 'Error: error sending request for url (http://127.0.0.1:9/eth/v1/beacon/light_client/finality_update): connection refused'; exit 1 ;; esac\ncase \" $* \" in *' close-job '*) echo 'Error: no job 0x00 (PDA x): nothing sent'; exit 1 ;; esac\nsleep {sleep_s}\ncurl -s -X POST {url}/advance > /dev/null\necho 'tx 47b265596e7f16673b29f1f5dc076dd9fb20a64ee49583665d33b1204f7152d4'\necho 'applied in block 77'\necho 'charged: fee 9000000 (payer balance 1 -> 0)'\n",
            d = dir.display()
        ),
    )
    .unwrap();
    Command::new("chmod").arg("755").arg(&cli).status().unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = dir.join("f.json");
    let mut cfg = json!({
            "program": codec::b58(&PROGRAM), "instance": format!("0x{}", codec::hex(&INSTANCE)), "operator": format!("Public/{}", codec::b58(&[9; 32])),
            "lez_rpc": format!("{url}/"), "ethereum_source": "rpc", "beacon_rpc": [url.clone()], "execution_rpc": [format!("{url}/")],
            "cli": cli, "wallet_dir": dir.join("wallet"), "state_dir": dir.join("state"), "status_listen": format!("127.0.0.1:{port}"),
            "poll_s": 30, "finality_interval_s": 0, "max_defer_s": 0, "balance_floor": "1000",
        });
    tweak(&mut cfg, &url);
    std::fs::write(&config, cfg.to_string()).unwrap();
    Setup { dir, config, world, status_port: port }
}

fn start(s: &Setup) -> Child {
    Command::new(env!("CARGO_BIN_EXE_lc-follower"))
        .args(["run", "--config"])
        .arg(&s.config)
        .env_remove("LCF_POLL_S")
        .env("LEZ_BRIDGE_NETWORK", "/stray/profile.json")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(s.dir.join("log.jsonl")).unwrap())
        .spawn()
        .unwrap()
}

fn status_file(s: &Setup) -> Value {
    std::fs::read_to_string(s.dir.join("state/status.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn until(what: &str, secs: u64, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A second `lc-follower run` on the same config: its exit code (killed after `secs` so a test
/// never hangs on a follower that did not refuse) and its stderr.
fn second_run(s: &Setup, secs: u64) -> (i32, String) {
    let err = s.dir.join("second.err");
    let mut c = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["run", "--config"]).arg(&s.config).stdin(Stdio::null()).stdout(Stdio::null()).stderr(std::fs::File::create(&err).unwrap()).spawn().unwrap();
    let t = Instant::now();
    let code = loop {
        if let Some(st) = c.try_wait().unwrap() {
            break st.code().unwrap_or(-1);
        }
        if t.elapsed() > Duration::from_secs(secs) {
            let _ = c.kill();
            let _ = c.wait();
            break -9;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    (code, std::fs::read_to_string(&err).unwrap_or_default())
}

fn signal(c: &Child) {
    Command::new("kill").arg("-TERM").arg(c.id().to_string()).status().unwrap();
}

fn wait_exit(c: &mut Child, secs: u64) -> i32 {
    let t = Instant::now();
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return s.code().unwrap_or(-1);
        }
        assert!(t.elapsed() < Duration::from_secs(secs), "did not exit within {secs} s");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn get_status(port: u16) -> Value {
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.write_all(b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

fn calls(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("cli-calls")).unwrap_or_default()
}

#[test]
fn one_send_then_a_clean_exit_on_sigterm() {
    let s = setup("send", 10_000_000, 0);
    let mut c = start(&s);
    until("the update to be applied", 20, || status_file(&s)["counts"]["submitted"] == 1);
    let fin = s.world.lock().unwrap().finalized;
    assert_eq!(s.world.lock().unwrap().slot, fin);
    let st = get_status(s.status_port);
    assert_eq!(st["counts"]["submitted"], 1);
    assert_eq!(st["last_tx"]["block"], 77);
    assert!(st["last_cycle"].is_string() && st["now"].is_string());
    let argv = calls(&s.dir);
    assert!(argv.contains("argv: attest update-public") && argv.contains("--kind finality") && argv.contains("--committees"), "{argv}");
    assert!(argv.contains(" --beacon http://127.0.0.1:"), "the beacon goes as --beacon (this CLI has no variable for it): {argv}");
    assert!(!argv.contains("/stray/profile.json") && !argv.contains("--network"), "a stray LEZ_BRIDGE_NETWORK is cleared without a profile: {argv}");
    assert!(argv.contains(&format!("env: {}", s.dir.join("wallet").display())), "the wallet folder reaches the CLI through its environment");
    until("the follower to settle into its poll", 10, || status_file(&s)["state"] == "following");
    signal(&c);
    assert_eq!(wait_exit(&mut c, 5), 0);
    assert_eq!(status_file(&s)["state"], "stopped");
    let log = std::fs::read_to_string(s.dir.join("log.jsonl")).unwrap();
    for l in log.lines() {
        let v: Value = serde_json::from_str(l).unwrap_or_else(|_| panic!("not a JSON log line: {l}"));
        assert!(v["ts"].is_string() && v["level"].is_string() && v["event"].is_string());
    }
    assert!(log.contains("\"event\":\"applied\"") && log.contains("\"event\":\"exit\""));
}

#[test]
fn sigterm_during_a_send_lets_it_finish() {
    let s = setup("slow", 10_000_000, 3);
    let mut c = start(&s);
    until("the send to start", 15, || calls(&s.dir).contains("argv:"));
    signal(&c);
    assert_eq!(wait_exit(&mut c, 15), 0, "exits cleanly once the running send is done");
    let fin = s.world.lock().unwrap().finalized;
    assert_eq!(s.world.lock().unwrap().slot, fin, "the send that was running completed");
    assert_eq!(status_file(&s)["counts"]["submitted"], 1);
    assert_eq!(status_file(&s)["state"], "stopped");
}

#[test]
fn a_second_signal_stops_a_running_send() {
    let s = setup("twice", 10_000_000, 30);
    let mut c = start(&s);
    until("the send to start", 15, || calls(&s.dir).contains("argv:"));
    signal(&c);
    std::thread::sleep(Duration::from_millis(300));
    signal(&c);
    let code = wait_exit(&mut c, 10);
    let (slot, fin) = {
        let w = s.world.lock().unwrap();
        (w.slot, w.finalized)
    };
    assert_ne!(slot, fin, "the send was stopped before it applied");
    assert!(code == 0 || code == 3, "exit {code}");
}

#[test]
fn under_the_balance_floor_it_stops_with_exit_3_and_sends_nothing() {
    let s = setup("floor", 10, 0);
    let mut c = start(&s);
    assert_eq!(wait_exit(&mut c, 15), 3);
    assert!(calls(&s.dir).is_empty());
    assert_eq!(status_file(&s)["state"], "stopped");
    assert!(status_file(&s)["detail"].as_str().unwrap().contains("under the floor"));
}

#[test]
fn check_reads_and_decides_but_sends_nothing() {
    let s = setup("check", 10_000_000, 0);
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["check", "--config"]).arg(&s.config).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["decision"].as_str().unwrap().contains("Finality"), "{v}");
    assert_eq!(v["next_committee_known"], true);
    assert!(calls(&s.dir).is_empty(), "check never runs the CLI");
}

#[test]
fn a_bad_config_exits_2() {
    let s = setup("bad", 10_000_000, 0);
    std::fs::write(&s.config, std::fs::read_to_string(&s.config).unwrap().replace("\"poll_s\":30", "\"poll_s\":5")).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["run", "--config"]).arg(&s.config).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("never polls faster"));
}

/// Finding 2 (follower half): one follower per state folder; a second exits 2.
#[test]
fn a_second_follower_on_the_same_state_folder_exits_2() {
    let s = setup("lock", 10_000_000, 0);
    let mut a = start(&s);
    until("the first follower to settle", 20, || status_file(&s)["state"] == "following");
    let (code, err) = second_run(&s, 10);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("lock") && err.contains("held"), "{err}");
    signal(&a);
    assert_eq!(wait_exit(&mut a, 5), 0);
}

/// Finding 7: a SIGTERM to the follower's whole process group (Ctrl-C, or a service manager that
/// signals the group) reaches the follower only; the running send finishes.
#[test]
fn a_group_wide_sigterm_still_lets_the_running_send_finish() {
    use std::os::unix::process::CommandExt;
    let s = setup("group", 10_000_000, 3);
    let mut c = Command::new(env!("CARGO_BIN_EXE_lc-follower"));
    c.args(["run", "--config"]).arg(&s.config).stdin(Stdio::null()).stdout(Stdio::null()).stderr(std::fs::File::create(s.dir.join("log.jsonl")).unwrap());
    c.process_group(0);
    let mut c = c.spawn().unwrap();
    until("the send to start", 15, || calls(&s.dir).contains("argv:"));
    Command::new("kill").args(["-TERM", "--", &format!("-{}", c.id())]).status().unwrap();
    assert_eq!(wait_exit(&mut c, 15), 0);
    let fin = s.world.lock().unwrap().finalized;
    assert_eq!(s.world.lock().unwrap().slot, fin, "the CLI was not in that group: the send completed");
    assert_eq!(status_file(&s)["counts"]["submitted"], 1);
}

/// Finding 7: a follower killed outright leaves its CLI running; that CLI still holds the state
/// folder's lock, so a new follower refuses to start beside it, and starts once it has ended.
#[test]
fn a_cli_left_by_a_killed_follower_keeps_a_new_follower_out_until_it_ends() {
    let s = setup("orphan", 10_000_000, 4);
    let mut c = start(&s);
    until("the send to start", 15, || calls(&s.dir).contains("argv:"));
    Command::new("kill").arg("-KILL").arg(c.id().to_string()).status().unwrap();
    let _ = c.wait();
    let (code, err) = second_run(&s, 10);
    assert_eq!(code, 2, "refused while the orphaned CLI runs: {err}");
    until("the orphaned send to finish", 15, || {
        let w = s.world.lock().unwrap();
        w.slot == w.finalized
    });
    std::thread::sleep(Duration::from_millis(500));
    let mut again = start(&s);
    until("the new follower to run", 15, || status_file(&s)["state"] == "following");
    signal(&again);
    assert_eq!(wait_exit(&mut again, 5), 0);
}

/// Finding 5: the first beacon API is down; the send goes through the second.
#[test]
fn a_dead_first_beacon_api_does_not_stop_sends() {
    let s = setup_with("beacons", 10_000_000, 0, |c, url| c["beacon_rpc"] = json!(["http://127.0.0.1:9", url]));
    let mut c = start(&s);
    until("the update to be applied", 20, || status_file(&s)["counts"]["submitted"] == 1);
    let calls = calls(&s.dir);
    assert!(calls.contains("--beacon http://127.0.0.1:9 ") && calls.matches("argv:").count() == 2, "tried the first, then the second: {calls}");
    signal(&c);
    assert_eq!(wait_exit(&mut c, 5), 0);
}

/// Finding 6: a LEZ RPC URL with a key in its path reaches the CLI through its environment only, and
/// the status file, GET /status and the log show its host alone. A keyed beacon URL is refused at
/// start: this branch's CLI takes the beacon only as `--beacon`, which `ps` shows.
#[test]
fn keyed_urls_stay_out_of_argv_status_and_log() {
    let s = setup_with("keys", 10_000_000, 0, |c, url| {
        c["lez_rpc"] = json!(format!("{url}/rpc/LEZSECRET"));
    });
    let mut c = start(&s);
    until("the update to be applied", 20, || status_file(&s)["counts"]["submitted"] == 1);
    let seen = calls(&s.dir);
    let argv = seen.lines().filter(|l| l.starts_with("argv:")).collect::<Vec<_>>().join("\n");
    assert!(!argv.contains("SECRET"), "{argv}");
    assert!(seen.contains("LEZSECRET"), "the CLI still gets the full URL, by environment");
    let st = get_status(s.status_port).to_string();
    let file = std::fs::read_to_string(s.dir.join("state/status.json")).unwrap();
    signal(&c);
    assert_eq!(wait_exit(&mut c, 5), 0);
    let log = std::fs::read_to_string(s.dir.join("log.jsonl")).unwrap();
    for (what, text) in [("GET /status", &st), ("status.json", &file), ("log", &log)] {
        assert!(!text.contains("SECRET"), "{what} holds a key: {text}");
    }
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(s.dir.join("state/status.json")).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(s.dir.join("state")).unwrap().permissions().mode() & 0o777, 0o700);
    // a keyed beacon URL: refused before anything runs, and the key is not echoed
    let k = setup_with("keys-beacon", 10_000_000, 0, |c, url| c["beacon_rpc"] = json!([format!("{url}/v3/BEACONSECRET")]));
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["run", "--config"]).arg(&k.config).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("--beacon") && !err.contains("BEACONSECRET"), "{err}");
    assert!(calls(&k.dir).is_empty());
}

/// lc-handoff.sh `check_start_guards`: a network profile that does not exist, and the official
/// chain (here: its zone, through a loopback forwarder) without a profile, stop start-up (exit 2)
/// before any CLI runs; with the profile, every CLI run gets `--network F` before `attest`.
#[test]
fn the_start_guards_and_the_network_profile() {
    let s = setup_with("guard-missing", 10_000_000, 0, |c, _| c["network_profile"] = json!("/nonexistent/logos-testnet.json"));
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["once", "--config"]).arg(&s.config).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("network_profile not found"));
    assert!(calls(&s.dir).is_empty());

    let s = setup("guard-official", 10_000_000, 0);
    s.world.lock().unwrap().zone = OFFICIAL_ZONE.into();
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["once", "--config"]).arg(&s.config).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("public Logos testnet without network_profile"));
    assert!(calls(&s.dir).is_empty());

    let profile = s.dir.join("logos-testnet.json");
    std::fs::write(&profile, json!({"name": "logos-testnet", "lez_protocol": "v0.4.1", "lez_zone_id": OFFICIAL_ZONE}).to_string()).unwrap();
    let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(&s.config).unwrap()).unwrap();
    cfg["network_profile"] = json!(profile);
    std::fs::write(&s.config, cfg.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["once", "--config"]).arg(&s.config).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let argv = calls(&s.dir);
    assert!(argv.contains(&format!("argv: --network {} attest update-public", profile.display())), "{argv}");
    // a profile pinning another zone than the chain's
    s.world.lock().unwrap().zone = format!("0x{}", "22".repeat(32));
    let out = Command::new(env!("CARGO_BIN_EXE_lc-follower")).args(["once", "--config"]).arg(&s.config).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("pins zone"));
}

/// Finding 9: Ethereum through the Logos modules (a stand-in logosctl answering beacon_api_module
/// and eth_rpc_module as their 0.2.0 APIs do); a module that reports another chain stops start-up.
#[test]
fn ethereum_through_the_logos_modules_and_a_wrong_chain_refused() {
    for (name, chain, want) in [("logos", "0xaa36a7", 0), ("logos-wrong", "0x1", 2)] {
        let s = setup_with(name, 10_000_000, 0, |_, _| {});
        let fin = s.world.lock().unwrap().finalized;
        let ctl = s.dir.join("logosctl");
        let reply = |v: Value| json!({ "result": v.to_string() }).to_string();
        let body = json!({"data": {"signature_slot": (fin + 40).to_string(), "finalized_header": {"beacon": {"slot": fin.to_string()}}}}).to_string();
        std::fs::write(s.dir.join("config_status"), reply(json!({"ok": true, "state": "configured", "chains": [11155111]}))).unwrap();
        std::fs::write(s.dir.join("lc_request"), reply(json!({"ok": true, "provider": "p", "body": body}))).unwrap();
        std::fs::write(s.dir.join("raw_rpc"), reply(json!({"ok": true, "result": chain}))).unwrap();
        std::fs::write(&ctl, format!("#!/bin/sh\necho \"$*\" >> '{d}/ctl-calls'\nexec cat '{d}'/\"$4\"\n", d = s.dir.display())).unwrap();
        Command::new("chmod").arg("755").arg(&ctl).status().unwrap();
        let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(&s.config).unwrap()).unwrap();
        cfg["ethereum_source"] = json!("logos_module");
        cfg["logos_call"] = json!([ctl.display().to_string(), "--json", "call"]);
        std::fs::write(&s.config, cfg.to_string()).unwrap();
        let mut c = start(&s);
        if want == 2 {
            assert_eq!(wait_exit(&mut c, 10), 2);
            continue;
        }
        until("the update to be applied", 20, || status_file(&s)["counts"]["submitted"] == 1);
        assert!(status_file(&s)["fixed"]["ethereum_source"].as_str().unwrap().contains("beacon_api_module"));
        let ctl_calls = std::fs::read_to_string(s.dir.join("ctl-calls")).unwrap();
        assert!(ctl_calls.contains("beacon_api_module lc_request 11155111 getLightClientFinalityUpdate") && ctl_calls.contains("eth_rpc_module raw_rpc 11155111 eth_chainId"), "{ctl_calls}");
        signal(&c);
        assert_eq!(wait_exit(&mut c, 5), 0);
    }
}
