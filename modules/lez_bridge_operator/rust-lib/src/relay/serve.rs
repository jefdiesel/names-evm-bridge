//! The relay's HTTP side, as `relayer.py`'s `Handler` and `Server`: `GET /relay/info` (or `/info`), `POST /relay`
//! (or `/`) and `POST /relay/burn`, on loopback only. One request is decided at a time; `queue` more wait, the rest
//! are answered "busy" at once. `CF-Connecting-IP` is believed only from the RPC filter, which proves itself with the
//! shared secret in `X-Relay-Auth`; any other caller is its TCP peer. The listener accepts without blocking and
//! looks at the stop flag every 50 ms, so the port is free again soon after a stop; a request stopped part way gets
//! no reply.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What answers the routes (the relay's decisions in the module; stand-ins in tests).
pub trait Decide: Send + Sync {
    fn info(&self) -> Value;
    fn claim(&self, body: &str, ip: &str) -> Value;
    fn burn(&self, body: &str, ip: &str) -> Value;
    fn max_body(&self) -> usize;
    fn busy(&self) -> Value;
}

pub const AUTH_HEADER: &str = "x-relay-auth";
const ACCEPT_SLICE: Duration = Duration::from_millis(50);
/// A request's headers and body must arrive within this.
const READ_BUDGET: Duration = Duration::from_secs(10);
const MAX_HEAD: usize = 16 * 1024;

/// A listen address that is loopback (`127.0.0.1:PORT`, `[::1]:PORT`, `localhost:PORT`).
pub fn loopback(listen: &str) -> Result<SocketAddr, String> {
    let fixed = listen.replace("localhost:", "127.0.0.1:");
    let a: SocketAddr = fixed.parse().map_err(|_| format!("listen {listen:?} is not HOST:PORT"))?;
    if !a.ip().is_loopback() {
        return Err(format!("listen {listen:?} must be loopback (the RPC filter is the public edge)"));
    }
    Ok(a)
}

/// The listener (bound now), its accept loop on its own thread until `stop`.
pub struct Server {
    pub addr: SocketAddr,
    pub done: Arc<AtomicBool>,
}

struct Shared {
    decide: Arc<dyn Decide>,
    auth: Option<String>,
    admitted: AtomicUsize,
    queue: usize,
    stop: Arc<AtomicBool>,
}

pub fn start(listen: &str, decide: Arc<dyn Decide>, auth: Option<String>, queue: usize, stop: Arc<AtomicBool>) -> Result<Server, String> {
    let addr = loopback(listen)?;
    let l = TcpListener::bind(addr).map_err(|e| format!("listen {listen}: {e}"))?;
    l.set_nonblocking(true).map_err(|e| format!("listen {listen}: {e}"))?;
    let addr = l.local_addr().map_err(|e| e.to_string())?;
    let done = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Shared { decide, auth, admitted: AtomicUsize::new(0), queue, stop: Arc::clone(&stop) });
    let d = Arc::clone(&done);
    std::thread::spawn(move || {
        while !shared.stop.load(Ordering::SeqCst) {
            match l.accept() {
                Ok((s, peer)) => {
                    let sh = Arc::clone(&shared);
                    std::thread::spawn(move || serve_one(&sh, s, peer));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(ACCEPT_SLICE),
                Err(_) => std::thread::sleep(ACCEPT_SLICE),
            }
        }
        drop(l);
        d.store(true, Ordering::SeqCst);
    });
    Ok(Server { addr, done })
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body_start: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn read_head(s: &mut TcpStream, deadline: Instant, stop: &AtomicBool) -> Option<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).into_owned();
            let mut lines = head.split("\r\n");
            let mut first = lines.next()?.split(' ');
            let (method, path) = (first.next()?.to_owned(), first.next()?.to_owned());
            let headers = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                .collect();
            return Some(Request { method, path, headers, body_start: buf[i + 4..].to_vec() });
        }
        if buf.len() > MAX_HEAD || Instant::now() >= deadline || stop.load(Ordering::SeqCst) {
            return None;
        }
        match s.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return None,
        }
    }
}

fn reply(s: &mut TcpStream, status: u16, obj: &Value) {
    let body = obj.to_string();
    let text = match status {
        200 => "OK",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Bad Request",
    };
    let _ = write!(
        s,
        "HTTP/1.1 {status} {text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = s.flush();
    // the rest of what the client sent is read and dropped, so closing does not reset the connection under the reply
    let _ = s.shutdown(std::net::Shutdown::Write);
    let until = Instant::now() + Duration::from_millis(500);
    let mut sink = [0u8; 8192];
    let mut taken = 0usize;
    while Instant::now() < until && taken < 1 << 20 {
        match s.read(&mut sink) {
            Ok(0) => break,
            Ok(k) => taken += k,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
    }
}

/// The client's address: `CF-Connecting-IP` only with the filter's secret, else the TCP peer.
fn client_ip(sh: &Shared, req: &Request, peer: &SocketAddr) -> String {
    if let (Some(auth), Some(given)) = (&sh.auth, req.header(AUTH_HEADER)) {
        if !given.is_empty() && constant_time_eq(given.as_bytes(), auth.as_bytes()) {
            if let Some(ip) = req.header("cf-connecting-ip").and_then(|v| v.trim().parse::<IpAddr>().ok()) {
                return ip.to_string();
            }
        }
    }
    peer.ip().to_string()
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Releases an admission slot when the request ends, however it ends.
struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn admit(sh: &Shared) -> Option<Slot<'_>> {
    let prev = sh.admitted.fetch_add(1, Ordering::SeqCst);
    let slot = Slot(&sh.admitted);
    (prev < 1 + sh.queue).then_some(slot)
}

fn serve_one(sh: &Shared, mut s: TcpStream, peer: SocketAddr) {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
    let deadline = Instant::now() + READ_BUDGET;
    let Some(req) = read_head(&mut s, deadline, &sh.stop) else { return };
    let path = req.path.split('?').next().unwrap_or("").trim_end_matches('/').to_owned();
    if req.method == "GET" {
        if path == "/relay/info" || path == "/info" {
            let Some(_slot) = admit(sh) else {
                return reply(&mut s, 200, &busy_waiting(sh));
            };
            let out = sh.decide.info();
            if !sh.stop.load(Ordering::SeqCst) {
                reply(&mut s, 200, &out);
            }
            return;
        }
        return reply(&mut s, 404, &json!({"ok": false, "reason": "not found"}));
    }
    if req.method != "POST" {
        return reply(&mut s, 404, &json!({"ok": false, "reason": "not found"}));
    }
    if !matches!(path.as_str(), "/relay" | "" | "/relay/burn") {
        return reply(&mut s, 404, &json!({"ok": false, "reason": "not found"}));
    }
    let n: i64 = req.header("content-length").and_then(|v| v.parse().ok()).unwrap_or(-1);
    let max = sh.decide.max_body();
    if n <= 0 || n as usize > max {
        return reply(&mut s, 413, &json!({"ok": false, "reason": "request too large or empty", "retry": false}));
    }
    let n = n as usize;
    let mut body = req.body_start.clone();
    let mut tmp = [0u8; 8192];
    while body.len() < n && Instant::now() < deadline && !sh.stop.load(Ordering::SeqCst) {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(k) => body.extend_from_slice(&tmp[..k]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(_) => return,
        }
    }
    if body.len() < n {
        return;
    }
    body.truncate(n);
    let text = String::from_utf8_lossy(&body).into_owned();
    let Some(_slot) = admit(sh) else {
        return reply(&mut s, 200, &busy_waiting(sh));
    };
    let ip = client_ip(sh, &req, &peer);
    let out = if path == "/relay/burn" { sh.decide.burn(&text, &ip) } else { sh.decide.claim(&text, &ip) };
    if !sh.stop.load(Ordering::SeqCst) {
        reply(&mut s, 200, &out);
    }
}

fn busy_waiting(sh: &Shared) -> Value {
    let mut b = sh.decide.busy();
    b["reason"] = json!("busy: too many requests waiting; retry");
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Slow {
        lock: Mutex<()>,
        ips: Mutex<Vec<String>>,
        wait: Duration,
    }

    impl Decide for Slow {
        fn info(&self) -> Value {
            json!({"payer": "P", "burns": true})
        }
        fn claim(&self, body: &str, ip: &str) -> Value {
            let _g = self.lock.lock().unwrap();
            self.ips.lock().unwrap().push(ip.to_owned());
            std::thread::sleep(self.wait);
            json!({"ok": true, "checked": true, "len": body.len()})
        }
        fn burn(&self, _body: &str, _ip: &str) -> Value {
            json!({"ok": true, "burn": true})
        }
        fn max_body(&self) -> usize {
            20000
        }
        fn busy(&self) -> Value {
            json!({"ok": false, "reason": "stale nonce: busy", "retry": true, "retry_after": 15})
        }
    }

    fn call(addr: SocketAddr, raw: &str) -> (u16, Value) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(raw.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        let status = out[9..12].parse().unwrap();
        let body = out.split("\r\n\r\n").nth(1).unwrap_or("");
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    fn post(addr: SocketAddr, path: &str, body: &str, headers: &str) -> (u16, Value) {
        call(addr, &format!("POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()))
    }

    fn server(wait: Duration, auth: Option<&str>) -> (Server, Arc<Slow>, Arc<AtomicBool>) {
        let d = Arc::new(Slow { lock: Mutex::new(()), ips: Mutex::new(vec![]), wait });
        let stop = Arc::new(AtomicBool::new(false));
        let s = start("127.0.0.1:0", d.clone(), auth.map(str::to_owned), 2, Arc::clone(&stop)).unwrap();
        (s, d, stop)
    }

    #[test]
    fn the_routes_and_the_body_cap() {
        let (srv, _d, stop) = server(Duration::ZERO, None);
        let a = srv.addr;
        assert_eq!(call(a, "GET /relay/info HTTP/1.1\r\n\r\n"), (200, json!({"payer": "P", "burns": true})));
        assert_eq!(call(a, "GET /info/ HTTP/1.1\r\n\r\n").0, 200);
        assert_eq!(call(a, "GET /other HTTP/1.1\r\n\r\n").0, 404);
        assert_eq!(post(a, "/relay", "{}", "").1["len"], json!(2));
        assert_eq!(post(a, "/", "{}", "").1["len"], json!(2));
        assert_eq!(post(a, "/relay/burn", "{}", "").1, json!({"ok": true, "burn": true}));
        assert_eq!(post(a, "/nope", "{}", "").0, 404);
        assert_eq!(post(a, "/relay", "", "").0, 413);
        let big = "x".repeat(20001);
        assert_eq!(post(a, "/relay", &big, "").0, 413);
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn requests_beyond_the_queue_are_busy() {
        let (srv, _d, stop) = server(Duration::from_millis(600), None);
        let a = srv.addr;
        let hs: Vec<_> = (0..5).map(|_| std::thread::spawn(move || post(a, "/relay", "{}", "").1)).collect();
        let out: Vec<Value> = hs.into_iter().map(|h| h.join().unwrap()).collect();
        let busy: Vec<&Value> = out.iter().filter(|o| o["ok"] != json!(true)).collect();
        assert_eq!((out.len(), busy.len()), (5, 5 - 3), "{out:?}");
        assert!(busy.iter().all(|b| b["retry"] == json!(true) && b["reason"].as_str().unwrap().contains("waiting")));
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn the_client_address_header_is_trusted_only_with_the_filters_secret() {
        let secret = "s".repeat(48);
        let (srv, d, stop) = server(Duration::ZERO, Some(&secret));
        let a = srv.addr;
        post(a, "/relay", "{}", &format!("CF-Connecting-IP: 198.51.100.1\r\nX-Relay-Auth: {secret}\r\n"));
        post(a, "/relay", "{}", &format!("CF-Connecting-IP: 198.51.100.1\r\nX-Relay-Auth: {}\r\n", "wrong".repeat(10)));
        post(a, "/relay", "{}", "CF-Connecting-IP: 198.51.100.1\r\n");
        assert_eq!(*d.ips.lock().unwrap(), vec!["198.51.100.1", "127.0.0.1", "127.0.0.1"]);
        stop.store(true, Ordering::SeqCst);
        let (srv, d, stop) = server(Duration::ZERO, None);
        post(srv.addr, "/relay", "{}", &format!("CF-Connecting-IP: 198.51.100.1\r\nX-Relay-Auth: {secret}\r\n"));
        assert_eq!(*d.ips.lock().unwrap(), vec!["127.0.0.1"], "no secret configured: never trusted");
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_stop_frees_the_port_and_it_binds_again() {
        let (srv, _d, stop) = server(Duration::ZERO, None);
        let port = srv.addr.port();
        stop.store(true, Ordering::SeqCst);
        let t = Instant::now();
        while !srv.done.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(1), "the accept loop ends within a second");
            std::thread::sleep(Duration::from_millis(10));
        }
        let d2 = Arc::new(Slow { lock: Mutex::new(()), ips: Mutex::new(vec![]), wait: Duration::ZERO });
        let stop2 = Arc::new(AtomicBool::new(false));
        let again = start(&format!("127.0.0.1:{port}"), d2, None, 2, Arc::clone(&stop2)).unwrap();
        assert_eq!(call(again.addr, "GET /relay/info HTTP/1.1\r\n\r\n").0, 200);
        stop2.store(true, Ordering::SeqCst);
        assert!(loopback("0.0.0.0:1").is_err() && loopback("192.0.2.2:1").is_err());
        assert!(loopback("[::1]:1").is_ok() && loopback("localhost:3297").is_ok());
    }
}
