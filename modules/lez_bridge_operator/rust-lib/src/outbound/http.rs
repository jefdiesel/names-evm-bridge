//! A small HTTP/1.1 GET for the Logos blockchain node's API, and a JSON POST for a LEZ sequencer's JSON-RPC
//! (outbound_prep's `getBlock`): `http://` only (a local or LAN node, the loopback forwarder), std only.
//! Reads in 250 ms slices and checks the stop flag between them, so a stop ends even a GET in flight (the host
//! fails an in-flight module call on unload, but nothing fails a socket read for us).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A GET's whole budget (the Python's `urlopen(timeout=60)` is per socket operation; this is per request).
pub const GET_TIMEOUT: Duration = Duration::from_secs(90);
/// The largest answer taken (a 5,000-slot window of the public testnet was 2.5 MB).
pub const MAX_BODY: usize = 64 << 20;
const SLICE: Duration = Duration::from_millis(250);

/// A parsed `http://host[:port][/base]` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeUrl {
    pub host: String,
    pub port: u16,
    pub base: String,
}

/// Parses a node URL, refusing what `l1sig-watchd.py install` refuses (a query, user info, a fragment: a key
/// must not sit in a config) and anything but `http://`.
pub fn parse_url(url: &str) -> Result<NodeUrl, String> {
    let rest = if let Some(r) = url.strip_prefix("http://") {
        r
    } else if url.starts_with("https://") {
        return Err(format!(
            "{url:?}: https is not supported by the node reader (use the node's http API on this machine or the LAN)"
        ));
    } else {
        return Err(format!("{url:?} is not an http URL"));
    };
    if url.contains('?') || url.contains('#') {
        return Err(format!(
            "{url:?} carries a query or fragment (a key?): give a keyless URL"
        ));
    }
    let (authority, base) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.contains('@') {
        return Err(format!("{url:?} carries user info (a key?): give a keyless URL"));
    }
    if authority.is_empty() {
        return Err(format!("{url:?} has no host"));
    }
    let (host, port) = if let Some(h) = authority.strip_prefix('[') {
        // [v6]:port
        let end = h.find(']').ok_or_else(|| format!("{url:?}: bad IPv6 host"))?;
        let host = &h[..end];
        let port = match &h[end + 1..] {
            "" => 80,
            p => p
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .ok_or_else(|| format!("{url:?}: bad port"))?,
        };
        (host.to_string(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| format!("{url:?}: bad port"))?),
            None => (authority.to_string(), 80),
        }
    };
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{url:?}: bad host"));
    }
    if base.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("{url:?}: bad path"));
    }
    Ok(NodeUrl {
        host,
        port,
        base: base.trim_end_matches('/').to_string(),
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Decodes a complete chunked body; `None` while it is not complete yet.
fn dechunk(mut b: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let Some(eol) = find(b, b"\r\n") else { return Ok(None) };
        let line = std::str::from_utf8(&b[..eol]).map_err(|_| "bad chunk size line".to_string())?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size {line:?}"))?;
        let start = eol + 2;
        if size == 0 {
            return Ok(Some(out));
        }
        if b.len() < start + size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&b[start..start + size]);
        if out.len() > MAX_BODY {
            return Err("answer larger than 64 MB".to_string());
        }
        b = &b[start + size + 2..];
    }
}

struct Head {
    status: u16,
    body_at: usize,
    length: Option<usize>,
    chunked: bool,
}

fn parse_head(buf: &[u8]) -> Result<Option<Head>, String> {
    let Some(end) = find(buf, b"\r\n\r\n") else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&buf[..end]);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;
    let (mut length, mut chunked) = (None, false);
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            if k == "content-length" {
                length = Some(v.parse().map_err(|_| format!("bad Content-Length {v:?}"))?);
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    Ok(Some(Head {
        status,
        body_at: end + 4,
        length,
        chunked,
    }))
}

/// GET `path` (starting with `/`) from the node at `url`: the body of a 200 answer, else why not. Gives up on
/// `stop` within about 250 ms and after `timeout`.
pub fn get(url: &str, path: &str, stop: &AtomicBool, timeout: Duration) -> Result<Vec<u8>, String> {
    request(url, "GET", path, None, stop, timeout)
}

/// POST a JSON `body` to `url` itself (a JSON-RPC endpoint): the body of a 200 answer, else why not. Same limits
/// as [`get`].
pub fn post(url: &str, body: &[u8], stop: &AtomicBool, timeout: Duration) -> Result<Vec<u8>, String> {
    request(url, "POST", "", Some(body), stop, timeout)
}

fn request(
    url: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    stop: &AtomicBool,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let u = parse_url(url)?;
    let deadline = Instant::now() + timeout;
    let addrs: Vec<_> = (u.host.as_str(), u.port)
        .to_socket_addrs()
        .map_err(|e| format!("{}:{}: {e}", u.host, u.port))?
        .collect();
    let mut stream = None;
    let mut last_err = format!("{}: no address", u.host);
    for a in addrs {
        if stop.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT.min(timeout)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = format!("connect {a}: {e}"),
        }
    }
    let mut s = stream.ok_or(last_err)?;
    s.set_read_timeout(Some(SLICE)).map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(CONNECT_TIMEOUT)).map_err(|e| e.to_string())?;
    let host = if u.host.contains(':') {
        format!("[{}]", u.host)
    } else {
        u.host.clone()
    };
    let host = if u.port == 80 {
        host
    } else {
        format!("{host}:{}", u.port)
    };
    let target = format!("{}{}", u.base, path);
    let target = if target.is_empty() { "/".to_string() } else { target };
    let extra = match body {
        Some(b) => format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()),
        None => String::new(),
    };
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nUser-Agent: lez_bridge_operator\r\n{extra}Connection: close\r\n\r\n",
    );
    let mut req = req.into_bytes();
    req.extend_from_slice(body.unwrap_or_default());
    s.write_all(&req).map_err(|e| format!("send: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let mut head: Option<Head> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("stopped".to_string());
        }
        if Instant::now() >= deadline {
            let shown = if path.is_empty() { target.as_str() } else { path };
            return Err(format!("{method} {shown}: timed out after {} s", timeout.as_secs()));
        }
        let eof = match s.read(&mut chunk) {
            Ok(0) => true,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_BODY + 64 * 1024 {
                    return Err("answer larger than 64 MB".to_string());
                }
                false
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(e) => return Err(format!("read: {e}")),
        };
        if head.is_none() {
            head = parse_head(&buf)?;
        }
        if let Some(h) = &head {
            let body = &buf[h.body_at..];
            let done = if h.chunked {
                dechunk(body)?
            } else if let Some(n) = h.length {
                (body.len() >= n).then(|| body[..n].to_vec())
            } else if eof {
                Some(body.to_vec())
            } else {
                None
            };
            if let Some(body) = done {
                if h.status != 200 {
                    let text = String::from_utf8_lossy(&body);
                    return Err(format!(
                        "HTTP Error {}: {}",
                        h.status,
                        text.chars().take(200).collect::<String>()
                    ));
                }
                return Ok(body);
            }
        }
        if eof {
            return Err("the node closed the connection before the answer was complete".to_string());
        }
    }
}

/// [`get`], parsed as JSON.
pub fn get_json(url: &str, path: &str, stop: &AtomicBool, timeout: Duration) -> Result<serde_json::Value, String> {
    let body = get(url, path, stop, timeout)?;
    serde_json::from_slice(&body).map_err(|e| format!("GET {path}: not JSON: {e}"))
}
