//! One tick of the watch, as `deploy/l1sig-watchd.py tick` makes it: read the gate's `pending()`,
//! `CONTEST_WINDOW()`, `checkpointTipId()`, `halted()` and `dispute()` (at the finality block); with a pending
//! update, run the check over the final slots from the update's start parent post to the LIB and every block
//! above it, and say plainly whether the owner must act:
//!
//! - `page`: the check found a conflict (ALARM), could not run (ERROR, or the start slot is unknown), is still
//!   INCOMPLETE with `page_hours` or less of the window left, found the window closed with no OK, a dispute is
//!   open, or the gate is halted;
//! - `warn`: INCOMPLETE with more time left; the window is closed after an OK (the owner's `finalize` is open); no
//!   update accepted for `stale_hours`;
//! - `ok` otherwise.
//!
//! Files, in the job's folder (`<persistence>/outbound_watch/`): `state.json` (anchor slots, per-digest records,
//! the checkpoint tip, the level), `status.json`, `alarm`, `last.txt`, `watch.log`, and each check's posts and
//! evidence in `runs/<journal digest[:16]>/<%Y%m%dT%H%M%SZ>/`, the newest [`KEEP_RUNS`] kept.

use super::abi::{bare, short};
use super::check::{check, CheckArgs, Source, Stopped};
use super::gate::{Finality, Gate, GateRpc};
use super::node::{PostsDoc, L1};
use super::{hours, iso, Fail};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub const KEEP_RUNS: usize = 4;
const LOG_ROTATE_BYTES: u64 = 1 << 20;

/// The job's settings (`jobs.outbound_watch` in `configure`).
#[derive(Clone, Debug, PartialEq)]
pub struct WatchConfig {
    pub gate: String,
    pub node_url: String,
    /// The start parent post's slot when no anchor is known for it (the Python's `--start-slot`).
    pub start_slot: Option<u64>,
    /// A post's MsgId and its L1 slot (the Python's `set-start --msg --slot`): the first update after a deploy
    /// starts from the checkpoint's post.
    pub start_msg: Option<(String, u64)>,
    pub page_hours: f64,
    pub stale_hours: f64,
    pub lookback_blocks: u64,
    pub eth_finality: Finality,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[default]
    Ok,
    Warn,
    Page,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Ok => "ok",
            Level::Warn => "warn",
            Level::Page => "page",
        }
    }

    pub(crate) fn parse(s: &str) -> Level {
        match s {
            "warn" => Level::Warn,
            "page" => Level::Page,
            _ => Level::Ok,
        }
    }
}

/// What a tick knows about one pending update (by journal digest).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DigestRecord {
    pub first_seen: i64,
    pub block: u64,
    pub last_ok: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_tx: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<i64>,
}

/// `state.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WatchState {
    #[serde(default)]
    pub anchors: BTreeMap<String, u64>,
    #[serde(default)]
    pub digests: BTreeMap<String, DigestRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip_changed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Level>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

/// Where the check's posts come from.
pub enum TickSource<'a> {
    /// The node (the job's own reads).
    Node(&'a mut dyn L1),
    /// Posts documents already read (the Python's `--posts`; tests).
    Docs(Vec<(String, PostsDoc)>),
}

/// What a tick decided.
#[derive(Clone, Debug)]
pub struct TickResult {
    pub level: Level,
    /// The level the tick before this one left.
    pub prev: Level,
    pub line: String,
    /// The check's whole output (empty when no check ran).
    pub full: String,
    /// `status.json`: at, level, line and what the tick read.
    pub status: Value,
    /// Whether to raise an `alarm` event: on a page, and on a level that changed.
    pub alert: bool,
}

pub fn load_state(dir: &Path) -> WatchState {
    std::fs::read(dir.join("state.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub(crate) fn save_json(path: &Path, v: &impl Serialize) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let mut out = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
    v.serialize(&mut ser).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, path)
}

/// The L1 slot of the post with `msg_id` among the posts a check read into `run_dir`, or `None` (the Python's
/// `anchor_slot`).
pub fn anchor_slot(run_dir: &Path, msg_id: &str) -> Option<u64> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(run_dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    for f in files {
        let Some(d) = std::fs::read(&f)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        for p in d.get("posts").and_then(Value::as_array).into_iter().flatten() {
            let m = p.get("msg_id").and_then(Value::as_str).map(bare);
            if m.as_deref() == Some(bare(msg_id).as_str()) {
                if let Some(s) = p.get("l1_slot").and_then(Value::as_u64) {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Keeps the newest `keep` folders under `parent`.
pub fn prune(parent: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(parent) else { return };
    let mut runs: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    runs.sort();
    let n = runs.len().saturating_sub(keep);
    for old in &runs[..n] {
        let _ = std::fs::remove_dir_all(old);
    }
}

fn run_stamp(now: i64) -> String {
    let s = iso(now); // 2026-12-21T00:00:00Z
    s.replace(['-', ':'], "")
}

fn evidence_files(run_dir: &Path) -> Vec<String> {
    let mut ev: Vec<String> = std::fs::read_dir(run_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let n = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    n.starts_with("evidence-") && n.ends_with(".json")
                })
                .map(|p| p.display().to_string())
                .collect()
        })
        .unwrap_or_default();
    ev.sort();
    ev
}

fn append_log(path: &Path, line: &str) {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) > LOG_ROTATE_BYTES {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// One tick in `dir` (the job's folder) at `now`. `Err(Stopped)` when the job was asked to stop part way: then
/// nothing is recorded (the state, the level and the files stay as the last finished tick left them).
pub fn tick(
    dir: &Path,
    cfg: &WatchConfig,
    rpc: &dyn GateRpc,
    source: TickSource<'_>,
    now: i64,
    stop: &AtomicBool,
    pause: Duration,
) -> Result<TickResult, Stopped> {
    let _ = std::fs::create_dir_all(dir);
    let mut st = load_state(dir);
    let prev = st.level.unwrap_or_default();
    if let Some((msg, slot)) = &cfg.start_msg {
        st.anchors.insert(bare(msg), *slot);
    }
    let (mut level, mut line, mut full) = (Level::Ok, String::new(), String::new());
    let mut extra = Map::new();
    let reads = (|| -> Result<_, Fail> {
        let g = Gate::open(rpc, &cfg.gate, cfg.eth_finality, pause, stop)?;
        let p = g.pending()?;
        let window = g.contest_window()?;
        let tip = g.checkpoint_tip()?;
        let halted = g.halted()?;
        let dispute = g.dispute()?;
        Ok((g, p, window, tip, halted, dispute))
    })();
    let reads = match reads {
        Ok(r) => Some(r),
        Err(Fail::Stopped) => return Err(Stopped),
        Err(Fail::Error { kind, msg }) => {
            level = Level::Page;
            line = format!("ERROR reading the gate: {kind}: {msg}");
            None
        }
    };
    if let Some((g, p, window, tip, halted, dispute)) = reads {
        if st.tip != Some(tip) {
            st.tip = Some(tip);
            st.tip_changed_at = Some(now);
        }
        let since = now - st.tip_changed_at.unwrap_or(now);
        extra.insert("checkpoint_tip".into(), json!(tip));
        extra.insert("tip_unchanged_for_s".into(), json!(since));
        if p.accepted_at == 0 {
            line = format!("no pending update; checkpoint tip LEZ {tip}");
            if since as f64 > cfg.stale_hours * 3600.0 {
                level = Level::Warn;
                line = format!(
                    "no update accepted for {} (checkpoint tip LEZ {tip}): withdrawals past it wait for the next update \
                     (RUNBOOK §7 steps 1-6)",
                    hours(since)
                );
            }
        } else {
            let digest = bare(&p.journal_digest);
            let left =
                i64::try_from(p.accepted_at).unwrap_or(i64::MAX) + i64::try_from(window).unwrap_or(i64::MAX) - now;
            st.digests.entry(digest.clone()).or_insert_with(|| DigestRecord {
                first_seen: now,
                block: p.block_id,
                ..DigestRecord::default()
            });
            extra.insert("pending_block".into(), json!(p.block_id));
            extra.insert("digest".into(), json!(format!("0x{digest}")));
            extra.insert("window_left_s".into(), json!(left));
            extra.insert("accepted_at".into(), json!(iso(p.accepted_at as i64)));
            extra.insert(
                "finalizable_at".into(),
                json!(iso(p.accepted_at as i64 + window as i64)),
            );
            let start = st.anchors.get(&bare(&p.start_parent)).copied().or(cfg.start_slot);
            let node_mode = matches!(source, TickSource::Node(_));
            if start.is_none() && node_mode {
                level = Level::Page;
                line = format!(
                    "cannot watch the pending update to LEZ {}: the slot of its start parent post 0x{} is unknown \
                     (configure jobs.outbound_watch.start_msg {{\"msg\": \"0x{}\", \"slot\": <its L1 slot>}}); window {} left",
                    p.block_id,
                    bare(&p.start_parent),
                    bare(&p.start_parent),
                    hours(left)
                );
            } else {
                let parent = dir.join("runs").join(short(&digest));
                let run_dir = parent.join(run_stamp(now));
                let _ = std::fs::create_dir_all(&run_dir);
                let mut submit_tx = st.digests.get(&digest).and_then(|r| r.submit_tx.clone());
                if submit_tx.is_none() {
                    match g.find_submit(&p.journal_digest, cfg.lookback_blocks) {
                        Ok(t) => submit_tx = Some(t),
                        Err(Fail::Stopped) => {
                            let _ = std::fs::remove_dir_all(&run_dir);
                            return Err(Stopped);
                        }
                        Err(_) => {} // the check searches again and says why
                    }
                }
                let src = match source {
                    TickSource::Node(l1) => {
                        let s = start.unwrap_or(0);
                        Source::Node {
                            l1,
                            slots: vec![(s, s)],
                        }
                    }
                    TickSource::Docs(d) => Source::Docs(d),
                };
                let args = CheckArgs {
                    gate: &g,
                    now,
                    submit_tx: submit_tx.clone(),
                    lookback: cfg.lookback_blocks,
                    out: &run_dir,
                };
                let out = match check(&args, src) {
                    Ok(o) => o,
                    Err(Stopped) => {
                        let _ = std::fs::remove_dir_all(&run_dir);
                        return Err(Stopped);
                    }
                };
                let rc = out.rc;
                full = out.text.trim().to_string();
                let first = full
                    .lines()
                    .next()
                    .map_or_else(|| format!("exit {rc}, no output"), str::to_string);
                let rec = st.digests.get_mut(&digest).expect("inserted above");
                if submit_tx.is_some() {
                    rec.submit_tx = submit_tx;
                }
                rec.last = Some(rc);
                rec.last_at = Some(now);
                extra.insert("check_exit".into(), json!(rc));
                extra.insert("run_dir".into(), json!(run_dir.display().to_string()));
                match rc {
                    0 => {
                        rec.last_ok = Some(now);
                        if let Some(s) = anchor_slot(&run_dir, &p.anchor_msg_id) {
                            st.anchors.insert(bare(&p.anchor_msg_id), s); // where the next update's run starts
                        }
                        if left <= 0 {
                            level = Level::Warn;
                            line = format!(
                                "{first} -- the window is closed and the check is OK: the owner's finalize is open (run \
                                 the check once more just before it)"
                            );
                        } else {
                            line = first;
                        }
                    }
                    1 => {
                        let ev = evidence_files(&run_dir);
                        level = Level::Page;
                        line = format!(
                            "{first} -- evidence: {}",
                            if ev.is_empty() {
                                "none written".to_string()
                            } else {
                                ev.join(", ")
                            }
                        );
                    }
                    3 => {
                        level = if left as f64 <= cfg.page_hours * 3600.0 {
                            Level::Page
                        } else {
                            Level::Warn
                        };
                        line = if level == Level::Warn {
                            first
                        } else {
                            format!("{first} -- still INCOMPLETE with {} left", hours(left))
                        };
                    }
                    _ => {
                        level = Level::Page;
                        line = format!(
                            "ERROR from the check (exit {rc}): {}",
                            full.lines().last().unwrap_or("")
                        );
                    }
                }
                if left <= 0 && rc != 0 {
                    level = Level::Page;
                    line = format!("the contest window is CLOSED and the last check is not OK: {line}");
                }
                prune(&parent, KEEP_RUNS);
            }
        }
        if dispute.at != 0 {
            // read on every tick, whatever the check's result: finalize reverts while it is open
            level = Level::Page;
            line = format!(
                "a DISPUTE is open on the gate ({}, opened {}, LEZ {}): finalize reverts until it is resolved; {line}",
                dispute.kind_name(),
                iso(dispute.at as i64),
                dispute.block_id
            );
        }
        if halted != 0 {
            level = Level::Page;
            line = format!("the gate is HALTED; {line}");
        }
    }
    st.level = Some(level);
    st.at = Some(now);
    let _ = save_json(&dir.join("state.json"), &st);
    let mut status = Map::new();
    status.insert("at".into(), json!(iso(now)));
    status.insert("level".into(), json!(level.as_str()));
    status.insert("line".into(), json!(line));
    status.extend(extra);
    let status = Value::Object(status);
    let _ = save_json(&dir.join("status.json"), &status);
    let _ = std::fs::write(dir.join("alarm"), format!("{}\n", level.as_str()));
    let _ = std::fs::write(
        dir.join("last.txt"),
        format!("{} {}: {line}\n\n{full}\n", iso(now), level.as_str()),
    );
    append_log(
        &dir.join("watch.log"),
        &format!("{} {} {line}\n", iso(now), level.as_str()),
    );
    Ok(TickResult {
        level,
        prev,
        alert: level == Level::Page || level != prev,
        line,
        full,
        status,
    })
}

/// Records that the post `msg` is at L1 slot `slot` (the Python's `set-start`): an update whose start parent post
/// it is gets watched from there.
pub fn set_start(dir: &Path, msg: &str, slot: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut st = load_state(dir);
    st.anchors.insert(bare(msg), slot);
    save_json(&dir.join("state.json"), &st)
}

/// The level a folder's last finished tick left (`ok` when none ran).
pub fn last_level(dir: &Path) -> Level {
    load_state(dir).level.unwrap_or_default()
}

/// The last tick's `status.json`, if one ran.
pub fn last_status(dir: &Path) -> Option<Value> {
    std::fs::read(dir.join("status.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// `Level` from a stored string (tolerant).
pub fn level_of(s: &str) -> Level {
    Level::parse(s)
}
