//! `outbound_watch`: the committee route's watcher (`deploy/l1sig-watchd.py` ticking `deploy/l1sig-watch.py`,
//! which reads the Logos blockchain node like `lez-bridge/l1sig/tools/l1sig-fetch.py`), as plain Rust behind
//! traits. Chain access comes in through [`gate::GateRpc`] (the `eth_rpc_module`'s `raw_rpc`) and
//! [`node::NodeGet`] (one GET of the node's HTTP API); `glue.rs` supplies the real ones.
//!
//! - [`abi`]: the gate's ABI words; [`gate`]: the gate reads at the finality block.
//! - [`encode`]: node JSON -> canonical transaction bytes, and the posts of a channel in a list of blocks.
//! - [`node`]: the node's header list paged to the LIB, blocks by id and by slot window; [`http`]: the GET.
//! - [`check`]: `l1sig-watch.py`'s check; [`watch`]: `l1sig-watchd.py`'s tick.
//!
//! `outbound_prep` (`deploy/l1sig-updater.py prep`): [`pick`] is `l1sig-update-prep.py` (the pick, the witness and
//! its check, in process); [`prep`] is the tick (the gate and vault reads, the LEZ blocks by `getBlock`, the
//! executor's steps as the operator's binaries, `ready/<N>/`).

pub mod abi;
pub mod check;
pub mod encode;
pub mod gate;
pub mod http;
pub mod node;
pub mod pick;
pub mod prep;
pub mod watch;

#[cfg(test)]
mod agreement;
#[cfg(test)]
mod prep_agreement;
#[cfg(test)]
mod prep_tests;
#[cfg(test)]
pub(crate) mod tests;

use std::fmt;

/// Why a read or a check did not finish: the job was asked to stop, or something failed (`kind` names it the
/// way the Python's exception type does: `RuntimeError`, `ValueError`, `RpcError`, `NodeError`, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    Stopped,
    Error { kind: &'static str, msg: String },
}

impl Fail {
    pub fn error(kind: &'static str, msg: impl Into<String>) -> Self {
        Fail::Error { kind, msg: msg.into() }
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Stopped => write!(f, "stopped"),
            Fail::Error { kind, msg } => write!(f, "{kind}: {msg}"),
        }
    }
}

/// `%Y-%m-%dT%H:%M:%SZ` of a Unix time in seconds (the Python's `iso`).
pub fn iso(t: i64) -> String {
    let ms = u64::try_from(t).unwrap_or(0).saturating_mul(1000);
    let s = crate::status::format_rfc3339_ms(ms);
    format!("{}Z", &s[..19])
}

/// The Python's `hours`: `"{h} h {m} min"`, with a leading `-` for a negative span.
pub fn hours(s: i64) -> String {
    if s >= 0 {
        format!("{} h {} min", s / 3600, s % 3600 / 60)
    } else {
        let s = -s;
        format!("-{} h {} min", s / 3600, s % 3600 / 60)
    }
}

/// Floor division as Python's `//` (the messages use it on negative numbers too).
pub fn floor_div(a: i64, b: i64) -> i64 {
    a.div_euclid(b)
}

/// Seconds since the epoch of a strict `%Y-%m-%dT%H:%M:%SZ` (the Python's `calendar.timegm(time.strptime(..))`),
/// or `None`.
pub fn parse_iso(at: &str) -> Option<i64> {
    let b = at.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' || b[19] != b'Z'
    {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = at.get(r)?;
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 61 {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + s)
}
