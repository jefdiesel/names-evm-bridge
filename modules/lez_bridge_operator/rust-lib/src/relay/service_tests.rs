//! The relay as it runs: stand-in `lez_core`, a stand-in `lez-bridge` (a shell script), a JSON-RPC stub for the
//! sequencer, real files and a real listener.

use super::chain::tests::{account_json, FakeLez};
use super::core::Settings;
use super::crypto::{b58_decode32, b58_encode, hex};
use super::service::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const PAYER: &str = "AQYyUrwix4BxvfDPz9x1CzjTeirqcdKc7k3D5mBAjxYJ";

pub fn tmp(label: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lez_op_relaysvc_{label}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The sequencer's JSON-RPC: the chain's identity and no transaction in a block, until `stop`.
pub fn sequencer(stop: Arc<AtomicBool>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let mut hdr = 1u64.to_le_bytes().to_vec();
    hdr.extend([0u8; 32]);
    hdr.extend([0x5a; 32]);
    hdr.extend([0u8; 16]);
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b64: String = hdr
        .chunks(3)
        .flat_map(|c| {
            let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
            (0..4).map(move |i| if i <= c.len() { A[((n >> (18 - 6 * i)) & 63) as usize] as char } else { '=' })
        })
        .collect();
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = l.accept() else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            let _ = s.set_nonblocking(false);
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let req: Value = loop {
                let Ok(n) = s.read(&mut tmp) else { break Value::Null };
                if n == 0 {
                    break Value::Null;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if let Ok(v) = serde_json::from_slice(&buf[i + 4..]) {
                        break v;
                    }
                }
            };
            let result = match req["method"].as_str() {
                Some("getChannelId") => json!("chan-A"),
                Some("getBlock") => json!(b64),
                _ => Value::Null,
            };
            let body = json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string();
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        }
    });
    url
}

/// A stand-in `lez-bridge`: `relay-payer-key`, and `relay-cosign` answering a claim (with a hash on `--submit`).
pub fn stand_in_cli(d: &Path, claimer: &str) -> PathBuf {
    let p = d.join("lez-bridge");
    let relay = json!({"ok": true, "nullifier": format!("0x{}", "11".repeat(32)), "commitment": format!("0x{}", "cc".repeat(32)),
                       "claimer": claimer, "leaf_index": 3, "gas_limit": 190210, "max_fee": "1700000", "cycles": 152168,
                       "payer_balance": "100000000", "payer_nonce": "0", "claimer_nonce": "0"});
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n relay-payer-key) echo PAYER_NEXT_KEY=02ab; echo ZONE_ID=671f ;;\n relay-cosign)\n  \
             case \"$*\" in *--submit*) echo 'RELAY {}' ;; *) echo 'RELAY {relay}' ;; esac ;;\nesac\n",
            {
                let mut s = relay.clone();
                s["tx_hash"] = json!("ee".repeat(32));
                s
            }
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

pub fn file_600(p: &Path, text: &str) {
    std::fs::write(p, text).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn job(d: &Path, rpc: &str, listen: &str) -> RelayJob {
    let w = d.join("wallet");
    std::fs::create_dir_all(&w).unwrap();
    file_600(&w.join("config"), "{\"sequencer_addr\": \"x\"}");
    file_600(&w.join("st"), "{}");
    let mut settings = Settings::new(PAYER, &b58_encode(&[9; 32]));
    settings.min_payer_balance = 1000;
    RelayJob {
        listen: listen.into(),
        sequencer: rpc.into(),
        cli: stand_in_cli(d, &b58_encode(&[5; 32])),
        wallet_config: w.join("config"),
        wallet_storage: w.join("st"),
        network: None,
        auth_file: None,
        desk_state: None,
        token_program: b58_encode(&[8; 32]),
        settings,
        queue: 2,
        cli_timeout: Duration::from_secs(20),
        bind_payer: true,
    }
}

pub struct SeqLez(pub FakeLez, pub String);

impl super::chain::LezCore for SeqLez {
    fn open(&self, c: &str, s: &str, p: &str) -> Result<i64, String> {
        self.0.open(c, s, p)
    }
    fn account(&self, id: &str) -> Result<String, String> {
        self.0.account(id)
    }
    fn balance(&self, id: &str) -> Result<String, String> {
        self.0.balance(id)
    }
    fn height(&self) -> Result<i64, String> {
        self.0.height()
    }
    fn sequencer_addr(&self) -> Result<String, String> {
        Ok(format!("{}/", self.1))
    }
}

pub fn lez_with_payer(rpc: &str, nonce: u64) -> Arc<SeqLez> {
    let lez = SeqLez(FakeLez::default(), rpc.to_owned());
    let id = hex(&b58_decode32(PAYER).unwrap());
    lez.0.accounts.lock().unwrap().insert(id.clone(), account_json(nonce, &[]));
    lez.0.balances.lock().unwrap().insert(id, "100000000".into());
    Arc::new(lez)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn post(port: u16, path: &str, body: &str) -> Value {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "POST {path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

fn get(port: u16, path: &str) -> Value {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap()
}

#[test]
fn the_relay_opens_binds_serves_a_claim_and_frees_its_port_on_stop() {
    let d = tmp("run");
    let stop_seq = Arc::new(AtomicBool::new(false));
    let rpc = sequencer(Arc::clone(&stop_seq));
    let port = free_port();
    let j = job(&d, &rpc, &format!("127.0.0.1:{port}"));
    let pw = d.join("pw");
    file_600(&pw, "s3cret-pw\n");
    let lez = lez_with_payer(&rpc, 0);
    let stop = Arc::new(AtomicBool::new(false));
    let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let ev = Arc::clone(&events);
    let svc = Service::open(j.clone(), d.join("claim_relay"), Some(pw.clone()), lez.clone(), Arc::clone(&stop),
        Box::new(move |e, _| ev.lock().unwrap().push(e.to_owned())), true)
    .map_err(|(e, c)| format!("{e} {c:?}"))
    .unwrap();
    // the wallet was opened (height 0 before), each lez_core call is in the checks by name
    assert_eq!(lez.0.calls.lock().unwrap().first().map(String::as_str), Some("open"));
    let snap = svc.pass().unwrap();
    let names: Vec<&str> = snap["checks"].as_array().unwrap().iter().map(|c| c["call"].as_str().unwrap()).collect();
    assert_eq!(names, ["lez_core.get_current_block_height", "lez_core.open", "lez_core.get_current_block_height",
                       "lez_core.get_sequencer_addr", "lez_core.get_account_public (payer)", "lez_core.get_balance (payer)", "bind_payer", "binding"]);
    assert_eq!(snap["payer_account"], json!({"nonce": 0, "balance": "100000000"}));
    // bound beside the wallet storage, mode 600
    let b = j.binding_path();
    assert_eq!(std::fs::metadata(&b).unwrap().permissions().mode() & 0o777, 0o600);
    let bound: Value = serde_json::from_str(&std::fs::read_to_string(&b).unwrap()).unwrap();
    assert_eq!((bound["payer"].clone(), bound["channel_id"].clone(), bound["genesis"].clone()), (json!(PAYER), json!("chan-A"), json!("5a".repeat(32))));
    // the CLI's home holds links to the configured files, never copies
    let home = d.join("claim_relay").join(CLI_HOME);
    assert_eq!(std::fs::read_link(home.join("storage.json")).unwrap(), j.wallet_storage);
    assert_eq!(std::fs::read_link(home.join("wallet_config.json")).unwrap(), j.wallet_config);
    // the routes
    let info = get(port, "/relay/info");
    assert_eq!((info["payer_next_key"].clone(), info["zone_id"].clone(), info["burns"].clone()), (json!("02ab"), json!("671f"), json!(true)));
    let tx = format!("ab{}cd", "5ec2e7".repeat(20));
    assert_eq!(post(port, "/relay", &json!({"tx": tx, "check_only": true}).to_string()), json!({"ok": true, "checked": true}));
    let sent = post(port, "/relay", &json!({"tx": tx}).to_string());
    assert_eq!(sent, json!({"ok": true, "tx_hash": "ee".repeat(32)}));
    assert_eq!(post(port, "/relay", &json!({"tx": "zz"}).to_string())["reason"], json!("tx is not hex (or too long)"));
    // a pass reads nothing new: still sent, in flight
    let snap = svc.pass().unwrap();
    assert_eq!((snap["records"]["sent"].clone(), snap["in_flight"].clone()), (json!(1), json!(true)));
    assert!(events.lock().unwrap().iter().any(|e| e == "SENT"));
    // nothing private on disk; every file 600
    let dir = d.join("claim_relay");
    for f in [STATE_FILE, LOG_FILE, STATUS_FILE] {
        let p = dir.join(f);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("5ec2e7") && !text.contains("s3cret"), "no transaction bytes, no password: {f}: {text}");
        if f != LOG_FILE {
            assert!(!text.contains("\"127.0.0.1\""), "the client's address is kept only as a keyed tag: {f}");
        }
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
    }
    let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tx-") || n.starts_with("out-") || n.starts_with("err-")).collect();
    assert!(left.is_empty(), "{left:?}");
    // a stop frees the port: a new relay binds it again (its state says the claim is in flight)
    stop.store(true, Ordering::SeqCst);
    let before = std::fs::read(dir.join(STATE_FILE)).unwrap();
    assert_eq!(svc.pass().unwrap_err(), "the relay was stopped", "a stopped relay decides nothing");
    svc.quiesce();
    assert_eq!(std::fs::read(dir.join(STATE_FILE)).unwrap(), before, "and writes nothing");
    std::thread::sleep(Duration::from_millis(300));
    let stop2 = Arc::new(AtomicBool::new(false));
    let svc2 = Service::open(j.clone(), d.join("claim_relay"), Some(pw), lez, Arc::clone(&stop2), Box::new(|_, _| ()), true)
        .map_err(|(e, _)| e)
        .unwrap();
    let busy = post(port, "/relay", &json!({"tx": tx}).to_string());
    assert!(busy["reason"].as_str().unwrap().starts_with("stale nonce: busy"), "{busy}");
    assert_eq!(svc2.snapshot()["in_flight"], json!(true));
    stop2.store(true, Ordering::SeqCst);
    stop_seq.store(true, Ordering::SeqCst);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn a_payer_that_signed_here_is_not_bound_and_an_unbound_payer_does_not_start() {
    let d = tmp("bind");
    let stop_seq = Arc::new(AtomicBool::new(false));
    let rpc = sequencer(Arc::clone(&stop_seq));
    let mut j = job(&d, &rpc, "127.0.0.1:1");
    let stop = Arc::new(AtomicBool::new(false));
    let (e, checks) = Service::open(j.clone(), d.join("cr"), None, lez_with_payer(&rpc, 3), Arc::clone(&stop), Box::new(|_, _| ()), false)
        .err()
        .unwrap();
    assert!(e.contains("nonce on this chain is 3"), "{e}");
    assert!(checks.iter().any(|c| c["call"] == json!("lez_core.get_account_public (payer)") && c["ok"] == json!(true)));
    j.bind_payer = false;
    let (e, _) = Service::open(j.clone(), d.join("cr"), None, lez_with_payer(&rpc, 0), Arc::clone(&stop), Box::new(|_, _| ()), false)
        .err()
        .unwrap();
    assert!(e.contains("no chain binding"), "{e}");
    // the open wallet reads from another sequencer: refused
    let other = SeqLez(FakeLez::default(), "http://127.0.0.1:2".into());
    *other.0.height.lock().unwrap() = 9;
    let (e, _) = Service::open(j, d.join("cr"), None, Arc::new(other), stop, Box::new(|_, _| ()), false).err().unwrap();
    assert!(e.contains("must be the same"), "{e}");
    stop_seq.store(true, Ordering::SeqCst);
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn the_shared_secret_file_must_be_600_and_long_enough() {
    let d = tmp("auth");
    let p = d.join("auth");
    std::fs::write(&p, "x".repeat(40)).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(load_auth(&p).unwrap_err().contains("auth_file"));
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(load_auth(&p).unwrap(), "x".repeat(40));
    file_600(&p, "short");
    assert!(load_auth(&p).unwrap_err().contains("at least 32"));
    std::fs::remove_dir_all(&d).unwrap();
}
