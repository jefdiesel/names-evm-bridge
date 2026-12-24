// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the follower tells its operator: one JSON log line per event (stderr), and a status
//! document kept in a file (mode 600, rewritten only when it changes, atomically) and served on
//! loopback only (`GET /status`). Neither holds a key: every URL in them is reduced to its host
//! (`sources::redact`), since provider URLs often carry an API key.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use crate::codec::{hex, Store, SLOTS_PER_PERIOD};
use crate::plan::Finality;

pub fn utc(ms: u64) -> String {
    // civil-from-days (Howard Hinnant), no time crate
    let s = ms / 1000;
    let (days, rem) = ((s / 86_400) as i64, s % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Structured log lines: `{"ts", "level", "event", ...fields}`, one per line, to stderr or a sink
/// (tests).
#[derive(Clone, Default)]
pub struct Log {
    pub sink: Option<Arc<Mutex<Vec<Value>>>>,
}

impl Log {
    pub fn event(&self, level: &str, event: &str, fields: &[(&str, Value)]) {
        let mut m = Map::new();
        m.insert("ts".into(), utc(now_ms()).into());
        m.insert("level".into(), level.into());
        m.insert("event".into(), event.into());
        for (k, v) in fields {
            m.insert((*k).into(), v.clone());
        }
        let v = Value::Object(m);
        match &self.sink {
            Some(s) => s.lock().unwrap().push(v),
            None => eprintln!("{v}"),
        }
    }
}

/// The status document. `doc` is shared with the loopback server.
#[derive(Clone)]
pub struct Status {
    pub doc: Arc<Mutex<Value>>,
    pub file: Option<PathBuf>,
    written: Arc<Mutex<String>>,
    beat: Arc<Mutex<u64>>,
}

impl Status {
    pub fn new(file: Option<PathBuf>, fixed: Value) -> Self {
        let doc = json!({
            "about": "lc-follower status (RFP-021 update-submitting component)",
            "fixed": fixed,
            "state": "starting", "detail": null,
            "store": null, "ethereum": null, "lag_slots": null, "balance": null,
            "pending": null, "last_tx": null,
            "counts": {"submitted": 0, "skipped_other": 0, "refused": 0, "reverted": 0, "over_cap": 0, "closed": 0},
        });
        Self { doc: Arc::new(Mutex::new(doc)), file, written: Arc::new(Mutex::new(String::new())), beat: Arc::new(Mutex::new(0)) }
    }

    fn edit(&self, f: impl FnOnce(&mut Map<String, Value>)) {
        let text = {
            let mut d = self.doc.lock().unwrap();
            f(d.as_object_mut().unwrap());
            serde_json::to_string_pretty(&*d).unwrap()
        };
        let mut w = self.written.lock().unwrap();
        if *w == text {
            return; // write only on change
        }
        if let Some(file) = &self.file {
            let tmp = file.with_extension("json.tmp");
            let write = || -> std::io::Result<()> {
                let mut o = std::fs::OpenOptions::new();
                o.write(true).create(true).truncate(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
                o.open(&tmp)?.write_all(text.as_bytes())?;
                std::fs::rename(&tmp, file)
            };
            if write().is_ok() {
                *w = text;
            }
        } else {
            *w = text;
        }
    }

    /// Liveness for readers of the file (the module's `follower()`): `heartbeat` / `heartbeat_ms`,
    /// rewritten at most once a minute while the process runs, whatever else changes. A reader
    /// that sees it older than a few poll intervals knows the follower is gone or stuck.
    pub fn heartbeat(&self, now_ms: u64) {
        {
            let mut b = self.beat.lock().unwrap();
            if now_ms.saturating_sub(*b) < 60_000 {
                return;
            }
            *b = now_ms;
        }
        self.edit(|d| {
            d.insert("heartbeat".into(), utc(now_ms).into());
            d.insert("heartbeat_ms".into(), now_ms.into());
        });
    }

    pub fn set_state(&self, state: &str, detail: Option<&str>) {
        self.edit(|d| {
            d.insert("state".into(), state.into());
            d.insert("detail".into(), detail.map_or(Value::Null, Into::into));
        });
    }

    /// The period gate's message while a period update waits (lc-handoff.sh), and whether it
    /// needs an operator (`needs_look`).
    pub fn set_gate(&self, why: Option<&str>, needs_look: bool) {
        self.edit(|d| {
            d.insert("period_wait".into(), why.map_or(Value::Null, Into::into));
            d.insert("needs_look".into(), needs_look.into());
        });
    }

    /// The weak-subjectivity alarm level (`ok`, `warn`, `page`, `emergency`, `stop`) and the hours left.
    pub fn set_alarm(&self, level: &str, hours_left: f64) {
        self.edit(|d| {
            d.insert("alarm".into(), serde_json::json!({"level": level, "hours_left": (hours_left * 10.0).round() / 10.0}));
        });
    }

    /// How many period jobs wait to be closed.
    pub fn set_open_jobs(&self, n: usize) {
        self.edit(|d| {
            d.insert("open_jobs".into(), n.into());
        });
    }

    pub fn set_pending(&self, target: Option<&str>, until_ms: Option<u64>) {
        self.edit(|d| {
            d.insert("pending".into(), target.map_or(Value::Null, |t| json!({"target": t, "deferred_until": until_ms.map(utc)})));
        });
    }

    pub fn observe(&self, s: &Store, eth: Finality, balance: u128, _now: u64) {
        self.edit(|d| {
            d.insert(
                "store".into(),
                json!({
                    "slot": s.slot, "period": s.slot / SLOTS_PER_PERIOD, "updates": s.updates,
                    "block_hash": format!("0x{}", hex(&s.block_hash)),
                    "current_committee": format!("0x{}", hex(&s.current_committee)),
                    "next_committee": s.next_committee.map(|c| format!("0x{}", hex(&c))),
                }),
            );
            d.insert("ethereum".into(), json!({"finalized_slot": eth.finalized_slot, "signature_slot": eth.signature_slot, "period": eth.signature_slot / SLOTS_PER_PERIOD}));
            d.insert("lag_slots".into(), eth.finalized_slot.saturating_sub(s.slot).into());
            d.insert("balance".into(), balance.to_string().into());
        });
    }

    pub fn count(&self, key: &str) {
        self.edit(|d| {
            let c = d.get_mut("counts").and_then(Value::as_object_mut).unwrap();
            let n = c.get(key).and_then(Value::as_u64).unwrap_or(0) + 1;
            c.insert(key.into(), n.into());
        });
    }

    pub fn last_tx(&self, step: &str, tx: Option<&str>, block: Option<u64>, fee: Option<u128>, at_ms: u64) {
        self.edit(|d| {
            d.insert("last_tx".into(), json!({"step": step, "tx": tx, "block": block, "fee": fee.map(|f| f.to_string()), "at": utc(at_ms)}));
        });
    }

    /// A send that was applied: the `submitted` count and `last_tx` in ONE edit, so a reader of the
    /// file or of `GET /status` never sees the new count without its transaction.
    pub fn applied(&self, step: &str, tx: Option<&str>, block: Option<u64>, fee: Option<u128>, at_ms: u64) {
        self.edit(|d| {
            let c = d.get_mut("counts").and_then(Value::as_object_mut).unwrap();
            let n = c.get("submitted").and_then(Value::as_u64).unwrap_or(0) + 1;
            c.insert("submitted".into(), n.into());
            d.insert("last_tx".into(), json!({"step": step, "tx": tx, "block": block, "fee": fee.map(|f| f.to_string()), "at": utc(at_ms)}));
        });
    }

    pub fn snapshot(&self) -> Value {
        self.doc.lock().unwrap().clone()
    }
}

/// Serve `GET /status` (and `/`) on a loopback address only, until the process exits. Anything
/// else is refused at start: the status is for the operator's own machine.
pub fn serve(addr: &str, status: Status, heartbeat: Arc<Mutex<u64>>) -> Result<SocketAddr, String> {
    let sa: SocketAddr = addr.parse().map_err(|e| format!("status_listen {addr}: {e}"))?;
    if !sa.ip().is_loopback() {
        return Err(format!("status_listen {addr}: only a loopback address (127.0.0.1 or ::1) is allowed"));
    }
    let l = TcpListener::bind(sa).map_err(|e| format!("status_listen {addr}: {e}"))?;
    let bound = l.local_addr().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { continue };
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut buf = [0u8; 1024];
            let n = c.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("");
            let (code, body) = if req.starts_with("GET ") && (path == "/status" || path == "/") {
                let mut v = status.snapshot();
                v["now"] = utc(now_ms()).into();
                v["last_cycle"] = utc(*heartbeat.lock().unwrap()).into();
                ("200 OK", v.to_string())
            } else {
                ("404 Not Found", "{\"error\":\"GET /status only\"}".to_owned())
            };
            let _ = write!(c, "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formats() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_795_052_000_000), "2026-11-19T01:33:20Z");
    }

    #[test]
    fn the_file_is_written_only_when_the_document_changes() {
        let dir = std::env::temp_dir().join(format!("lcf-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("status.json");
        let s = Status::new(Some(f.clone()), json!({"instance": "0x01"}));
        s.set_state("following", Some("x"));
        let m1 = std::fs::metadata(&f).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        s.set_state("following", Some("x"));
        assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), m1, "same content: not rewritten");
        s.count("submitted");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["counts"]["submitted"], 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_heartbeat_is_written_at_most_once_a_minute() {
        let s = Status::new(None, json!({}));
        s.heartbeat(1_000_000);
        assert_eq!(s.snapshot()["heartbeat_ms"], 1_000_000);
        s.heartbeat(1_030_000);
        assert_eq!(s.snapshot()["heartbeat_ms"], 1_000_000);
        s.heartbeat(1_060_000);
        assert_eq!(s.snapshot()["heartbeat_ms"], 1_060_000);
    }

    #[test]
    fn the_server_binds_loopback_only_and_answers_status() {
        assert!(serve("0.0.0.0:0", Status::new(None, json!({})), Arc::new(Mutex::new(0))).unwrap_err().contains("loopback"));
        let s = Status::new(None, json!({"instance": "0x02"}));
        s.set_state("following", None);
        let addr = serve("127.0.0.1:0", s, Arc::new(Mutex::new(0))).unwrap();
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.write_all(b"GET /status HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
        let body: Value = serde_json::from_str(out.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["state"], "following");
        assert_eq!(body["fixed"]["instance"], "0x02");
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.write_all(b"POST /status HTTP/1.1\r\n\r\n").unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 404"));
    }
}
