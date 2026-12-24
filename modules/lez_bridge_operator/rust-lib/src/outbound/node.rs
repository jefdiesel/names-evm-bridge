//! Reading the Logos blockchain node, as `deploy/l1sig-watch.py --node` does: every block from the LIB to the tip
//! (the header list paged down to the LIB, then each block by id), then the final slots from the start parent
//! post's slot up to the LIB in 10,000-slot windows, at most one GET a second. Each read is a posts document
//! (`l1sig-fetch.py collect`'s layout) stamped with what it covered (`read`), written into the check's folder.
//!
//! `blockchain_module` runs a whole node in process, so the job reads an existing node's HTTP API instead (a
//! known limit: the RFP names LEZ and Ethereum modules, none for the Logos blockchain).

use super::abi::bare;
use super::encode::{era_of, extract, finish_posts, Post};
use super::Fail;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// At most one GET a second (the Python's `--rate 1`).
pub const GET_GAP: Duration = Duration::from_secs(1);
/// The header list's page limit before giving up (the Python's `pages=40`).
pub const MAX_HEADER_PAGES: usize = 40;
/// The final windows' size (the Python's `windows_to(size=10_000)`).
pub const WINDOW: u64 = 10_000;

/// A block the node did not serve.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unreachable {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub error: String,
}

/// What a posts document covered (the Python's `stamp`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ReadRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip_slot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib_slot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, rename = "final", skip_serializing_if = "Option::is_none")]
    pub final_: Option<Vec<(u64, u64)>>,
}

/// A posts document, as `l1sig-fetch.py collect` writes it (`read` added by the check).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostsDoc {
    #[serde(default)]
    pub what: String,
    pub channel: String,
    #[serde(default)]
    pub era: Option<String>,
    #[serde(default)]
    pub committee: Value,
    #[serde(default)]
    pub posts: Vec<Post>,
    #[serde(default)]
    pub configs: Vec<Value>,
    #[serde(default)]
    pub unreachable: Vec<Unreachable>,
    #[serde(default)]
    pub anomalies: Vec<String>,
    #[serde(default)]
    pub gets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ReadRecord>,
}

/// `/cryptarchia/info`'s `cryptarchia_info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    pub tip: String,
    pub lib: String,
    pub slot: u64,
    pub lib_slot: u64,
}

/// Which blocks a collect reads.
#[derive(Clone, Copy, Debug)]
pub enum Collect<'a> {
    /// These blocks, by id (above the LIB: not final when read).
    Ids(&'a [String]),
    /// The final blocks in a slot window, both ends included.
    Slots(u64, u64),
}

/// The node, as the check reads it. [`HttpL1`] is the real one; tests use stand-ins at this level (as the Python
/// tests replace `node_get` and `collect`).
pub trait L1 {
    fn info(&mut self) -> Result<NodeInfo, Fail>;
    /// One page of the header list from `from` towards `to`.
    fn headers(&mut self, from: &str, to: &str) -> Result<Vec<String>, Fail>;
    /// The channel's posts in those blocks, under the gate's era word.
    fn collect(&mut self, what: Collect<'_>, channel: &str, era: &str) -> Result<PostsDoc, Fail>;
}

/// One GET of the node's API (`path` from `/`), parsed as JSON. `glue.rs` makes it an HTTP GET; it must give up
/// soon after `stop` is set.
pub trait NodeGet {
    fn get(&self, path: &str, stop: &AtomicBool) -> Result<Value, String>;
}

fn node_error(msg: String) -> Fail {
    Fail::error("NodeError", msg)
}

fn runtime(msg: String) -> Fail {
    Fail::error("RuntimeError", msg)
}

/// The node over [`NodeGet`]: paced (at most one GET per `gap`), the stop flag checked before each GET and
/// inside the pacing sleep.
pub struct HttpL1<'a> {
    get: &'a dyn NodeGet,
    stop: &'a AtomicBool,
    gap: Duration,
    last: Option<Instant>,
    channel_state: Option<Value>,
    gets: usize,
}

impl<'a> HttpL1<'a> {
    pub fn new(get: &'a dyn NodeGet, stop: &'a AtomicBool, gap: Duration) -> Self {
        Self {
            get,
            stop,
            gap,
            last: None,
            channel_state: None,
            gets: 0,
        }
    }

    /// GETs made so far.
    pub fn gets(&self) -> usize {
        self.gets
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// One paced GET; `Err(Ok(msg))` is the node's or the network's failure, `Err(Err(Stopped))` a stop.
    fn fetch(&mut self, path: &str) -> Result<Value, Result<String, Fail>> {
        if let Some(last) = self.last {
            let until = last + self.gap;
            loop {
                if self.stopped() {
                    return Err(Err(Fail::Stopped));
                }
                let now = Instant::now();
                if now >= until {
                    break;
                }
                std::thread::sleep((until - now).min(Duration::from_millis(50)));
            }
        }
        if self.stopped() {
            return Err(Err(Fail::Stopped));
        }
        self.gets += 1;
        let r = self.get.get(path, self.stop);
        self.last = Some(Instant::now());
        if self.stopped() {
            return Err(Err(Fail::Stopped));
        }
        r.map_err(Ok)
    }

    fn fetch_or_fail(&mut self, path: &str) -> Result<Value, Fail> {
        match self.fetch(path) {
            Ok(v) => Ok(v),
            Err(Ok(e)) => Err(node_error(format!("GET {path}: {e}"))),
            Err(Err(f)) => Err(f),
        }
    }

    fn channel(&mut self, channel: &str) -> Result<Value, Fail> {
        if self.channel_state.is_none() {
            let v = self.fetch_or_fail(&format!("/channel/{channel}"))?;
            self.channel_state = Some(v);
        }
        Ok(self.channel_state.clone().unwrap_or(Value::Null))
    }
}

fn as_u64(v: Option<&Value>, what: &str) -> Result<u64, Fail> {
    match v {
        Some(Value::Number(n)) => n.as_u64().ok_or_else(|| node_error(format!("{what} is not a slot"))),
        Some(Value::String(s)) => s.parse().map_err(|_| node_error(format!("{what} is not a slot"))),
        _ => Err(node_error(format!("{what} is missing"))),
    }
}

fn as_str(v: Option<&Value>, what: &str) -> Result<String, Fail> {
    v.and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| node_error(format!("{what} is missing")))
}

impl L1 for HttpL1<'_> {
    fn info(&mut self) -> Result<NodeInfo, Fail> {
        let v = self.fetch_or_fail("/cryptarchia/info")?;
        let i = v
            .get("cryptarchia_info")
            .ok_or_else(|| node_error("/cryptarchia/info: no cryptarchia_info".to_string()))?;
        Ok(NodeInfo {
            tip: as_str(i.get("tip"), "cryptarchia_info.tip")?,
            lib: as_str(i.get("lib"), "cryptarchia_info.lib")?,
            slot: as_u64(i.get("slot"), "cryptarchia_info.slot")?,
            lib_slot: as_u64(i.get("lib_slot"), "cryptarchia_info.lib_slot")?,
        })
    }

    fn headers(&mut self, from: &str, to: &str) -> Result<Vec<String>, Fail> {
        let path = format!("/cryptarchia/headers?from={from}&to={to}");
        let v = self.fetch_or_fail(&path)?;
        let ids = v
            .as_array()
            .ok_or_else(|| node_error(format!("GET {path}: not a list")))?;
        ids.iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| node_error(format!("GET {path}: an id is not a string")))
            })
            .collect()
    }

    fn collect(&mut self, what: Collect<'_>, channel: &str, era: &str) -> Result<PostsDoc, Fail> {
        let era_kind = era_of(era).map_err(|e| Fail::error("ValueError", format!("era {era}: {e}")))?;
        let mut gets = Vec::new();
        let mut unreachable = Vec::new();
        let (blocks, finalized) = match what {
            Collect::Slots(lo, hi) => {
                let path = format!("/cryptarchia/blocks?slot_from={lo}&slot_to={hi}");
                gets.push(path.clone());
                let v = self.fetch_or_fail(&path)?;
                let list = v
                    .as_array()
                    .cloned()
                    .ok_or_else(|| node_error(format!("GET {path}: not a list")))?;
                (list, true)
            }
            Collect::Ids(ids) => {
                let mut got = Vec::with_capacity(ids.len());
                for id in ids {
                    let path = format!("/cryptarchia/blocks/{id}");
                    gets.push(path.clone());
                    match self.fetch(&path) {
                        Ok(b) => got.push(b),
                        // an orphaned (uncle) block the node does not serve: record what it answered
                        Err(Ok(e)) => unreachable.push(Unreachable {
                            id: Some(id.clone()),
                            error: e.chars().take(200).collect(),
                        }),
                        Err(Err(f)) => return Err(f),
                    }
                }
                (got, false)
            }
        };
        let (posts, configs) =
            extract(&blocks, channel, &era_kind, finalized).map_err(|e| runtime(format!("collect: {e}")))?;
        let had_channel = self.channel_state.is_some();
        let st = self.channel(channel)?;
        if !had_channel {
            gets.push(format!("/channel/{channel}"));
        }
        let keys: Vec<String> = st
            .get("accredited_keys")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        Ok(PostsDoc {
            what: "channel posts collected read-only by lez_bridge_operator (outbound_watch)".to_string(),
            channel: bare(channel),
            era: Some(bare(era)),
            committee: json!({
                "keys": keys,
                "configuration_threshold": st.get("configuration_threshold").cloned().unwrap_or(Value::Null),
                "transfer_threshold": st.get("transfer_threshold").cloned().unwrap_or(Value::Null),
                "posting_timeframe": st.get("posting_timeframe").cloned().unwrap_or(Value::Null),
                "posting_timeout": st.get("posting_timeout").cloned().unwrap_or(Value::Null),
                "config_tip": st.get("config_tip_hash").cloned().unwrap_or(Value::Null),
            }),
            posts: finish_posts(posts, &keys),
            configs,
            unreachable,
            anomalies: Vec::new(),
            gets,
            read: None,
        })
    }
}

/// The node's block ids from `tip` down to `lib`, both included (the Python's `headers_to_lib`): the node answers
/// at most 512 a page (seen 2026-12-21), each page starting at its `from`: page from the last id until `lib`
/// comes back.
pub fn headers_to_lib(l1: &mut dyn L1, tip: &str, lib: &str) -> Result<Vec<String>, Fail> {
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut frm = tip.to_string();
    for _ in 0..MAX_HEADER_PAGES {
        let page = l1.headers(&frm, lib)?;
        let new: Vec<String> = page.iter().filter(|i| !seen.contains(*i)).cloned().collect();
        if let Some(first) = page.first() {
            if *first != frm {
                return Err(runtime(format!("the header page from {frm} starts at {first}")));
            }
        }
        for i in &new {
            seen.insert(i.clone());
        }
        ids.extend(new.iter().cloned());
        if page.iter().any(|i| i == lib) {
            return Ok(ids);
        }
        if new.is_empty() {
            return Err(runtime(format!("the header list stops at {frm} before the LIB {lib}")));
        }
        frm = page.last().cloned().unwrap_or_default();
    }
    Err(runtime(format!(
        "more than {MAX_HEADER_PAGES} header pages between the tip and the LIB"
    )))
}

/// The given final windows and more up to `lib`, every one cut to at most `size` slots (the Python's
/// `windows_to`).
pub fn windows_to(slots: &[(u64, u64)], lib: u64, size: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(lo, hi) in slots {
        let mut a = lo;
        while a <= hi {
            out.push((a, hi.min(a + size - 1)));
            a += size;
        }
    }
    let mut hi = out.iter().map(|w| w.1).max();
    while let Some(h) = hi {
        if lib <= h {
            break;
        }
        out.push((h + 1, lib.min(h + size)));
        hi = Some(lib.min(h + size));
    }
    out
}

fn write_doc(path: &Path, doc: &PostsDoc) -> Result<(), Fail> {
    let data = serde_json::to_vec(doc).map_err(|e| Fail::error("OSError", e.to_string()))?;
    std::fs::write(path, data).map_err(|e| Fail::error("OSError", format!("{}: {e}", path.display())))
}

/// Every block from the LIB to the tip, then the given final windows and more up to that LIB (the Python's
/// `read_node`). Writes each posts document into `out` (`watch-posts-recent.json`, `watch-posts-<lo>-<hi>.json`)
/// and returns them in that order.
pub fn read_node(
    l1: &mut dyn L1,
    slots: &[(u64, u64)],
    channel: &str,
    era: &str,
    out: &Path,
    at: &str,
) -> Result<Vec<PostsDoc>, Fail> {
    std::fs::create_dir_all(out).map_err(|e| Fail::error("OSError", format!("{}: {e}", out.display())))?;
    let i = l1.info()?;
    let ids = headers_to_lib(l1, &i.tip, &i.lib)?;
    let mut recent = l1.collect(Collect::Ids(&ids), channel, era)?;
    recent.read = Some(ReadRecord {
        recent: Some("all".to_string()),
        tip_slot: Some(i.slot),
        lib_slot: Some(i.lib_slot),
        lib_id: Some(i.lib.clone()),
        blocks: Some(ids.len() as u64),
        at: Some(at.to_string()),
        final_: Some(Vec::new()),
    });
    write_doc(&out.join("watch-posts-recent.json"), &recent)?;
    let mut docs = vec![recent];
    for (lo, hi) in windows_to(slots, i.lib_slot, WINDOW) {
        let mut d = l1.collect(Collect::Slots(lo, hi), channel, era)?;
        d.read = Some(ReadRecord {
            final_: Some(vec![(lo, hi)]),
            at: Some(at.to_string()),
            ..ReadRecord::default()
        });
        write_doc(&out.join(format!("watch-posts-{lo}-{hi}.json")), &d)?;
        docs.push(d);
    }
    Ok(docs)
}
