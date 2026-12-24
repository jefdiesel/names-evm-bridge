//! `deploy/l1sig-update-prep.py` (RUNBOOK §7 steps 2-3) in process: the channel's final posts from the start post's
//! slot to the LIB (read from the node, or posts documents already read), merged (`load`), cut where the final slots
//! read stop (`read_to`), the update's run, anchor and signers picked (`pick`), the witness written
//! (`l1sig-fetch.py witness --kind update`: [`witness_json`]) and checked and turned into the guest's input with the
//! vendored `l1sig_core` (what `l1sig-witness check` and `borsh` do). Same refusals, texts and files as the Python;
//! nothing here sends anything.

use super::abi::bare;
use super::encode::Post;
use super::node::{Collect, PostsDoc, L1};
use super::Fail;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The final windows' size (the Python's `windows_to(size=10_000)`).
pub const WINDOW: u64 = 10_000;
/// The files of an earlier run removed first (an earlier run's files must not pass for this one's).
pub const OUTPUTS: [&str; 4] = ["w.json", "w.bin", "pick.json", "posts.json"];

/// A refusal of the pick (the Python's `Refuse`, exit 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refuse(pub String);

/// The posts documents merged (the Python's `load`), in its key order for `posts.json`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Merged {
    pub channel: String,
    pub era: Option<String>,
    pub committee: Value,
    pub what: String,
    pub posts: Vec<Post>,
    pub configs: Vec<Value>,
    pub final_ranges: Vec<(u64, u64)>,
}

/// Overlapping or touching slot ranges merged (the Python's `merge`).
pub fn merge(ranges: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut r = ranges.to_vec();
    r.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (a, b) in r {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// The given windows cut at `lib` (a window above it dropped), each at most `size` slots, and more up to `lib` (the
/// prep's `windows_to`; outbound_watch's keeps windows above the LIB).
pub fn windows_to(slots: &[(u64, u64)], lib: u64, size: u64) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(lo, hi) in slots {
        let top = hi.min(lib);
        let mut a = lo;
        while a <= top {
            out.push((a, top.min(a.saturating_add(size - 1))));
            a = match a.checked_add(size) {
                Some(n) => n,
                None => break,
            };
        }
    }
    let mut hi = out.iter().map(|w| w.1).max();
    while let Some(h) = hi {
        if lib <= h {
            break;
        }
        let w = (h + 1, lib.min(h.saturating_add(size)));
        out.push(w);
        hi = Some(w.1);
    }
    out
}

/// `/cryptarchia/blocks?slot_from=A&slot_to=B` anywhere in a GET (the Python's `SLOT_GET.search`).
fn slot_get(g: &str) -> Option<(u64, u64)> {
    const K: &str = "/cryptarchia/blocks?slot_from=";
    let i = g.find(K)? + K.len();
    let rest = &g[i..];
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    let a = rest[..n].parse().ok()?;
    let rest = rest[n..].strip_prefix("&slot_to=")?;
    let m = rest.bytes().take_while(u8::is_ascii_digit).count();
    let b = rest[..m].parse().ok()?;
    Some((a, b))
}

fn value_error(msg: String) -> Fail {
    Fail::error("ValueError", msg)
}

/// Merges collect outputs (the Python's `load`): one channel, era and committee (keys, threshold, config tip); posts
/// deduplicated by MsgId (a final copy wins over a not-final one; two copies must carry the same transaction); the
/// config ops and the final slot ranges read (`read.final`, else the `--slots` GETs) kept. `docs` are (path, doc).
pub fn load(docs: &[(String, PostsDoc)]) -> Result<Merged, Fail> {
    let mut m: Option<Merged> = None;
    let mut ranges = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let names: Vec<&str> = docs.iter().map(|(p, _)| p.rsplit('/').next().unwrap_or(p)).collect();
    for (path, d) in docs {
        if !d.anomalies.is_empty() || !d.unreachable.is_empty() {
            return Err(value_error(format!(
                "{path}: collect recorded {} anomalies and {} blocks it could not read: read again, or pick by hand",
                d.anomalies.len(),
                d.unreachable.len()
            )));
        }
        let doc = m.get_or_insert_with(|| Merged {
            channel: d.channel.clone(),
            era: d.era.clone(),
            committee: d.committee.clone(),
            what: format!("merged by l1sig-update-prep.py from {}", names.join(", ")),
            posts: Vec::new(),
            configs: Vec::new(),
            final_ranges: Vec::new(),
        });
        if bare(&d.channel) != bare(&doc.channel) {
            return Err(value_error(format!("{path}: channel {} differs from {}", d.channel, doc.channel)));
        }
        let (de, me) = (d.era.clone().unwrap_or_default(), doc.era.clone().unwrap_or_default());
        if bare(&de) != bare(&me) {
            return Err(value_error(format!(
                "{path}: era {} differs from {}",
                d.era.as_deref().unwrap_or("None"),
                doc.era.as_deref().unwrap_or("None")
            )));
        }
        for k in ["keys", "configuration_threshold", "config_tip"] {
            if d.committee.get(k) != doc.committee.get(k) {
                return Err(value_error(format!(
                    "{path}: the committee's {k} differs (a config change between reads: pick by hand)"
                )));
            }
        }
        doc.configs.extend(d.configs.iter().cloned());
        match d.read.as_ref().and_then(|r| r.final_.as_ref()) {
            Some(f) => ranges.extend(f.iter().copied()),
            None => ranges.extend(d.gets.iter().filter_map(|g| slot_get(g))),
        }
        for p in &d.posts {
            match at.get(&p.msg_id) {
                None => {
                    at.insert(p.msg_id.clone(), doc.posts.len());
                    doc.posts.push(p.clone());
                }
                Some(&i) if doc.posts[i].tx != p.tx => {
                    return Err(value_error(format!(
                        "{path}: post 0x{}… read twice with different transactions",
                        bare(&p.msg_id).chars().take(16).collect::<String>()
                    )));
                }
                Some(&i) => {
                    if p.l1_final_when_read && !doc.posts[i].l1_final_when_read {
                        doc.posts[i] = p.clone();
                    }
                }
            }
        }
    }
    let mut doc = m.ok_or_else(|| Fail::error("TypeError", "no posts documents to merge (no final window to read)"))?;
    doc.final_ranges = merge(&ranges);
    Ok(doc)
}

fn ranges_text(r: &[(u64, u64)]) -> String {
    if r.is_empty() {
        return "none".to_string();
    }
    r.iter().map(|(a, b)| format!("{a}..{b}")).collect::<Vec<_>>().join(", ")
}

fn carries(p: &Post, id: u64) -> bool {
    p.lez_block_id == Some(id)
}

/// The highest slot the read is contiguous to from the start post, capped at `lib`: the pick's LIB (the Python's
/// `read_to`). Refuses when the start post's slot is not inside a final range read.
pub fn read_to(posts: &[Post], first: u64, lib: u64, final_ranges: &[(u64, u64)]) -> Result<u64, Refuse> {
    let Some(s0) = posts.iter().find(|p| carries(p, first)).map(|p| p.l1_slot) else {
        return Ok(lib); // pick names it
    };
    match final_ranges.iter().find(|(a, b)| *a <= s0 && s0 <= *b) {
        Some(&(_, b)) => Ok(lib.min(b)),
        None => Err(Refuse(format!(
            "the start post's L1 slot {s0} is not inside the final slots read ({}): read from its slot",
            ranges_text(final_ranges)
        ))),
    }
}

/// The update's anchor, its signers and its run (the posts from the first to the last signer).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picked {
    pub anchor: Post,
    pub signers: Vec<Post>,
    pub run: Vec<Post>,
}

fn id_of(p: &Post) -> String {
    p.lez_block_id.map_or("None".to_string(), |i| i.to_string())
}

/// The pick (the Python's `pick`): the MsgId chain from the post carrying LEZ block `first`, final posts only, a
/// fork or re-post refused, cut before a gap or a block hash that does not recompute; the anchor (the first post at
/// or after `cover`, else the newest post with the threshold after it) and the signers (the first post of each
/// committee key after the anchor, until the threshold). With `final_ranges`, those must hold the start post's slot
/// through the LIB without a hole.
#[allow(clippy::too_many_arguments)]
pub fn pick(
    posts: &[Post],
    keys: &[String],
    threshold: usize,
    lib: u64,
    first: u64,
    cover: Option<u64>,
    checkpoint_msg: Option<&str>,
    final_ranges: Option<&[(u64, u64)]>,
    configs: &[Value],
) -> Result<Picked, Refuse> {
    let starts: Vec<&Post> = posts.iter().filter(|p| carries(p, first)).collect();
    if starts.is_empty() {
        return Err(Refuse(format!(
            "no post carries LEZ block {first} (the run's first: checkpointTipId() + 1) in the posts read"
        )));
    }
    if starts.len() > 1 {
        return Err(Refuse(format!(
            "{} posts carry LEZ block {first} (a re-post after a reorg?): pick by hand",
            starts.len()
        )));
    }
    let start = starts[0];
    if let Some(cm) = checkpoint_msg {
        if bare(&start.parent) != bare(cm) {
            return Err(Refuse(format!(
                "the post carrying LEZ block {first} follows MsgId 0x{}, not the gate's checkpointMsg() 0x{}",
                bare(&start.parent),
                bare(cm)
            )));
        }
    }
    let mut by_parent: HashMap<&str, Vec<&Post>> = HashMap::new();
    for p in posts {
        by_parent.entry(p.parent.as_str()).or_default().push(p);
    }
    let s0 = start.l1_slot;
    if let Some(fr) = final_ranges {
        if !fr.iter().any(|(a, b)| *a <= s0 && lib <= *b) {
            return Err(Refuse(format!(
                "the final slots read ({}) do not hold {s0} (the start post) through the LIB {lib} without a hole: a \
                 fork there would not be seen; read the missing slots",
                ranges_text(fr)
            )));
        }
    }
    if let Some(late) = configs.iter().find(|c| c.get("l1_slot").and_then(as_u64).is_some_and(|s| s >= s0)) {
        return Err(Refuse(format!(
            "a ChannelConfig op of the channel at L1 slot {}, at or after the start post: the committee read is not \
             the run's; pick by hand",
            late.get("l1_slot").map_or_else(String::new, value_text)
        )));
    }
    let mut chain: Vec<&Post> = vec![start];
    let mut seen: HashSet<&str> = HashSet::new();
    seen.insert(start.msg_id.as_str());
    loop {
        let last = chain[chain.len() - 1];
        let nxt = by_parent.get(last.msg_id.as_str()).map(Vec::as_slice).unwrap_or(&[]);
        if nxt.len() > 1 {
            return Err(Refuse(format!(
                "{} posts follow the post of LEZ block {} (a fork or a re-post): pick by hand",
                nxt.len(),
                id_of(last)
            )));
        }
        let Some(n) = nxt.first() else { break };
        if n.lez_block_id.is_none() {
            return Err(Refuse(format!(
                "a post without a LEZ block (MsgId 0x{}…) follows the post of LEZ block {}: pick by hand",
                bare(&n.msg_id).chars().take(16).collect::<String>(),
                id_of(last)
            )));
        }
        if !seen.insert(n.msg_id.as_str()) {
            break; // a MsgId cycle cannot come from real posts; stop rather than loop
        }
        chain.push(n);
    }
    let mut run: Vec<&Post> = Vec::new();
    let mut stop = String::new();
    for p in &chain {
        if p.l1_slot > lib || !p.l1_final_when_read {
            break;
        }
        if let Some(prev) = run.last() {
            if p.lez_block_id != prev.lez_block_id.map(|i| i + 1) {
                stop = format!(
                    "; the run ends before a gap: the chain goes from LEZ block {} to {}",
                    id_of(prev),
                    id_of(p)
                );
                break;
            }
        }
        if !p.lez_hash_ok {
            stop = format!("; the run ends before LEZ block {}: its block hash does not recompute", id_of(p));
            break;
        }
        run.push(p);
    }
    if run.is_empty() {
        return Err(Refuse(format!(
            "the post carrying LEZ block {first} (L1 slot {}) is above the LIB {lib} or was not read from a final slot \
             window{stop}",
            chain[0].l1_slot
        )));
    }
    let signers_after = |i: usize| -> Option<Vec<&Post>> {
        let mut got: Vec<&Post> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for p in &run[i + 1..] {
            if keys.contains(&p.signer) && seen.insert(p.signer.as_str()) {
                got.push(p);
                if got.len() == threshold {
                    return Some(got);
                }
            }
        }
        None
    };
    let last = run[run.len() - 1];
    let (i, sig) = match cover {
        Some(cover) => {
            let Some(i) = run.iter().position(|p| p.lez_block_id.is_some_and(|b| b >= cover)) else {
                return Err(Refuse(format!(
                    "no final post at or after LEZ block {cover} yet: the newest final post of the run carries {} (L1 \
                     slot {}, LIB {lib}){stop}",
                    id_of(last),
                    last.l1_slot
                )));
            };
            match signers_after(i) {
                Some(s) => (i, s),
                None => {
                    let n = run[i + 1..]
                        .iter()
                        .filter(|p| keys.contains(&p.signer))
                        .map(|p| p.signer.as_str())
                        .collect::<HashSet<_>>()
                        .len();
                    return Err(Refuse(format!(
                        "after anchor {}, {n} of the threshold {threshold} committee keys have a final post (LIB {lib}): \
                         wait for the LIB{stop}",
                        id_of(run[i])
                    )));
                }
            }
        }
        None => {
            let found = (0..run.len()).rev().find_map(|i| signers_after(i).map(|s| (i, s)));
            match found {
                Some(x) => x,
                None => {
                    return Err(Refuse(format!(
                        "no post of the run {first}..{} has the threshold {threshold} of committee keys after it among \
                         final posts (LIB {lib}): wait for the LIB{stop}",
                        id_of(last)
                    )))
                }
            }
        }
    };
    let end_msg = &sig[sig.len() - 1].msg_id;
    let end = run.iter().position(|p| p.msg_id == *end_msg).expect("a signer is in the run");
    Ok(Picked {
        anchor: run[i].clone(),
        signers: sig.into_iter().cloned().collect(),
        run: run[..=end].iter().map(|p| (*p).clone()).collect(),
    })
}

fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---- the witness (l1sig-fetch.py witness --kind update) ----

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WitnessCommittee {
    pub channel: String,
    pub config_id: String,
    pub threshold: u64,
    pub keys: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WitnessAnchor {
    pub block_id: i64,
    pub block_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WitnessStart {
    pub parent: String,
    pub tip: WitnessAnchor,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WitnessPost {
    pub tx: String,
    pub sig: Option<String>,
}

/// `w.json`, in the Python's key order.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WitnessJson {
    pub kind: &'static str,
    pub era: Option<String>,
    pub committee: WitnessCommittee,
    pub anchor: WitnessAnchor,
    pub start: WitnessStart,
    pub next_era: Option<String>,
    pub posts: Vec<WitnessPost>,
}

fn threshold_of(c: &Value) -> Result<u64, Fail> {
    match c.get("configuration_threshold") {
        None => Err(Fail::error("KeyError", "'configuration_threshold'")),
        Some(v) => as_u64(v).ok_or_else(|| {
            value_error(format!("invalid literal for int() with base 10: {}", value_text(v)))
        }),
    }
}

fn keys_of(c: &Value) -> Result<Vec<String>, Fail> {
    let k = c.get("keys").ok_or_else(|| Fail::error("KeyError", "'keys'"))?;
    k.as_array()
        .ok_or_else(|| Fail::error("TypeError", "the committee's keys are not a list"))?
        .iter()
        .map(|x| x.as_str().map(str::to_string).ok_or_else(|| Fail::error("TypeError", "a committee key is not a string")))
        .collect()
}

/// The witness of an update (the Python's `cmd_witness --kind update --from FIRST --anchor A --sign S`): the run
/// from the post carrying `first` to the last signed one by MsgId, signatures kept only on `sign`. `Err` carries
/// the tool's own message (the Python exits with it).
pub fn witness_json(doc: &Merged, first: u64, anchor: u64, sign: &[u64]) -> Result<WitnessJson, String> {
    let mut by_lez: HashMap<u64, &Post> = HashMap::new();
    for p in &doc.posts {
        if let Some(b) = p.lez_block_id {
            by_lez.insert(b, p);
        }
    }
    let top = *sign.iter().max().ok_or("--sign: no post to sign")?;
    let a = *by_lez.get(&anchor).ok_or(format!("no post carries LEZ block {anchor}"))?;
    if !by_lez.contains_key(&first) || first > anchor {
        return Err(format!("--from {first}: no such post at or before the anchor"));
    }
    let mut by_parent: HashMap<&str, &Post> = HashMap::new();
    for p in &doc.posts {
        by_parent.insert(p.parent.as_str(), p);
    }
    let mut run: Vec<&Post> = vec![by_lez[&first]];
    while run[run.len() - 1].lez_block_id != Some(top) {
        let last = run[run.len() - 1];
        let nxt = by_parent
            .get(last.msg_id.as_str())
            .ok_or(format!("the MsgId chain breaks after LEZ block {}", id_of(last)))?;
        if run.len() > doc.posts.len() {
            return Err(format!("the MsgId chain loops after LEZ block {}", id_of(last)));
        }
        run.push(nxt);
    }
    let c = &doc.committee;
    let config_id = match c.get("config_tip").and_then(Value::as_str) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "00".repeat(32),
    };
    let threshold = threshold_of(c).map_err(|e| e.to_string())?;
    Ok(WitnessJson {
        kind: "update",
        era: doc.era.clone(),
        committee: WitnessCommittee {
            channel: doc.channel.clone(),
            config_id,
            threshold,
            keys: c.get("keys").cloned().unwrap_or(Value::Null),
        },
        anchor: WitnessAnchor {
            block_id: anchor as i64,
            block_hash: a.lez_block_hash.clone(),
        },
        start: WitnessStart {
            parent: run[0].parent.clone(),
            tip: WitnessAnchor {
                block_id: run[0].lez_block_id.map_or(-1, |b| b as i64 - 1),
                block_hash: run[0].lez_prev_hash.clone(),
            },
        },
        next_era: None,
        posts: run
            .iter()
            .map(|p| WitnessPost {
                tx: p.tx.clone(),
                sig: p.lez_block_id.filter(|b| sign.contains(b)).map(|_| p.signature.clone()),
            })
            .collect(),
    })
}

/// JSON as Python's `json.dump(obj, f, indent=1)` writes it (ASCII text here: hex, numbers, null).
pub fn py_json(v: &impl Serialize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
    v.serialize(&mut ser).map_err(|e| e.to_string())?;
    Ok(out)
}

/// What `l1sig-witness check` prints first for an update witness (`src/bin/l1sig-witness.rs`), or its refusal as
/// the prep reports it; and the guest input `l1sig-witness borsh` writes.
pub fn check_and_borsh(w: &Value) -> Result<(String, Vec<u8>), String> {
    use l1sig_core::json::{parse, Parsed};
    let parsed = parse(w).map_err(|e| format!("l1sig-witness: l1sig-witness: {e}"))?;
    let Parsed::Update(wit, anchor) = parsed else {
        return Err("l1sig-witness: the witness is not an update's".to_string());
    };
    let e = l1sig_core::check_endorsement(&wit, &anchor).map_err(|e| format!("l1sig-witness: REFUSED {e}"))?;
    let line = format!(
        "endorsers {} of committee threshold {} (bitmap {:#b}); extended {}, skipped {}",
        e.signers(),
        e.threshold,
        e.signer_bitmap,
        e.extended,
        e.skipped
    );
    let bytes = borsh::to_vec(&wit).map_err(|e| format!("l1sig-witness: l1sig-witness: borsh: {e}"))?;
    Ok((line.chars().take(120).collect(), bytes))
}

/// `pick.json`, in the Python's key order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickRecord {
    pub from: u64,
    pub anchor: u64,
    pub signers: Vec<u64>,
    pub signer_keys: Vec<String>,
    pub last: u64,
    pub posts: usize,
    pub lib: u64,
    pub threshold: u64,
    pub checkpoint_msg: Option<String>,
    pub check: String,
}

/// Where the prep's posts come from.
pub enum PostsSource<'a> {
    /// Posts documents already read, as (path, doc), final at `lib` (the Python's `--posts F ... --lib SLOT`).
    Docs { docs: Vec<(String, PostsDoc)>, lib: u64 },
    /// The node: its LIB, then the windows from `slots` up to it (the Python's `--node --slots --channel --era`).
    Node { l1: &'a mut dyn L1, slots: Vec<(u64, u64)>, channel: String, era: String },
}

/// The prep's settings (the Python's arguments but the source).
pub struct PrepArgs {
    pub first: u64,
    pub checkpoint_msg: Option<String>,
    pub cover: Option<u64>,
    pub out: PathBuf,
    /// Check the witness and write `w.bin` (the Python's `--witness-bin`; the job always does).
    pub check: bool,
}

/// What the prep did: its exit code (0 picked, 1 refused, 2 error), what it printed, and what it picked.
#[derive(Clone, Debug, Default)]
pub struct PrepOut {
    pub rc: i32,
    pub stdout: String,
    pub stderr: String,
    pub merged: Option<Merged>,
    pub pick: Option<PickRecord>,
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), Fail> {
    std::fs::write(path, bytes).map_err(|e| Fail::error("OSError", format!("{}: {e}", path.display())))
}

enum Stop {
    Refuse(Refuse, u64, u64),
    Fail(Fail),
}

impl From<Fail> for Stop {
    fn from(f: Fail) -> Self {
        Stop::Fail(f)
    }
}

/// The Python's `main`; `None` only when the job was asked to stop part way (nothing to report).
pub fn prep_main(a: &PrepArgs, source: PostsSource<'_>) -> Option<PrepOut> {
    let _ = std::fs::create_dir_all(&a.out);
    for n in OUTPUTS {
        let _ = std::fs::remove_file(a.out.join(n));
    }
    let mut out = PrepOut::default();
    match prep_inner(a, source, &mut out) {
        Ok(()) => {}
        Err(Stop::Refuse(Refuse(e), lib, given)) => {
            let cut = if lib < given {
                format!(
                    " (the final slots read stop at {lib}, before the LIB {given}: read slots {}..{given} too)",
                    lib + 1
                )
            } else {
                String::new()
            };
            out.stderr = format!("REFUSED: {e}{cut}\n");
            out.rc = 1;
            out.pick = None;
        }
        Err(Stop::Fail(Fail::Stopped)) => return None,
        Err(Stop::Fail(Fail::Error { kind, msg })) => {
            out.stderr = format!("ERROR: {kind}: {msg}\n");
            out.rc = 2;
            out.pick = None;
        }
    }
    Some(out)
}

fn prep_inner(a: &PrepArgs, source: PostsSource<'_>, out: &mut PrepOut) -> Result<(), Stop> {
    let (docs, mut lib, given) = match source {
        PostsSource::Docs { docs, lib } => (docs, lib, lib),
        PostsSource::Node { l1, slots, channel, era } => {
            let lib = l1.info()?.lib_slot;
            let mut docs = Vec::new();
            for (lo, hi) in windows_to(&slots, lib, WINDOW) {
                let mut d = l1.collect(Collect::Slots(lo, hi), &bare(&channel), &bare(&era))?;
                d.what = "channel posts collected read-only by lez_bridge_operator (outbound_prep)".to_string();
                let p = a.out.join(format!("posts-{lo}-{hi}.json"));
                write(&p, &py_json(&d).map_err(|e| Fail::error("OSError", e))?)?;
                docs.push((p.display().to_string(), d));
            }
            (docs, lib, lib)
        }
    };
    let doc = load(&docs)?;
    let c = &doc.committee;
    lib = read_to(&doc.posts, a.first, lib, &doc.final_ranges).map_err(|r| Stop::Refuse(r, lib, given))?;
    let keys = keys_of(c)?;
    let threshold = threshold_of(c)?;
    let picked = pick(
        &doc.posts,
        &keys,
        usize::try_from(threshold).unwrap_or(usize::MAX),
        lib,
        a.first,
        a.cover,
        a.checkpoint_msg.as_deref(),
        Some(&doc.final_ranges),
        &doc.configs,
    )
    .map_err(|r| Stop::Refuse(r, lib, given))?;
    write(&a.out.join("posts.json"), &py_json(&doc).map_err(|e| Fail::error("OSError", e))?)?;
    let ids: Vec<u64> = picked.signers.iter().filter_map(|p| p.lez_block_id).collect();
    let anchor_id = picked.anchor.lez_block_id.unwrap_or_default();
    let w = witness_json(&doc, a.first, anchor_id, &ids)
        .map_err(|e| Fail::error("RuntimeError", format!("l1sig-fetch-041.py: {e}")))?;
    let wpath = a.out.join("w.json");
    let mut wbytes = py_json(&w).map_err(|e| Fail::error("OSError", e))?;
    wbytes.push(b'\n');
    write(&wpath, &wbytes)?;
    // the witness step finds posts by block id; the pick followed the MsgId chain
    let same = w.anchor.block_hash == picked.anchor.lez_block_hash
        && w.posts.len() == picked.run.len()
        && w.posts.iter().zip(&picked.run).all(|(x, p)| x.tx == p.tx)
        && w.start.parent == picked.run[0].parent;
    if !same {
        return Err(Fail::error(
            "RuntimeError",
            "the witness's run is not the picked run (a post id or block hash differs): pick by hand",
        )
        .into());
    }
    let mut checked = "not checked (no --witness-bin)".to_string();
    let mut wbin = None;
    if a.check {
        let v = serde_json::to_value(&w).map_err(|e| Fail::error("RuntimeError", e.to_string()))?;
        let (line, bytes) = check_and_borsh(&v).map_err(|e| Fail::error("RuntimeError", e))?;
        checked = if line.trim().is_empty() { "checked".to_string() } else { line };
        let p = a.out.join("w.bin");
        write(&p, &bytes)?;
        wbin = Some(p);
    }
    let last = picked.run[picked.run.len() - 1].lez_block_id.unwrap_or_default();
    let rec = PickRecord {
        from: a.first,
        anchor: anchor_id,
        signers: ids.clone(),
        signer_keys: picked.signers.iter().map(|p| p.signer.clone()).collect(),
        last,
        posts: picked.run.len(),
        lib,
        threshold,
        checkpoint_msg: a.checkpoint_msg.as_deref().map(bare).filter(|s| !s.is_empty()),
        check: checked.clone(),
    };
    write(&a.out.join("pick.json"), &py_json(&rec).map_err(|e| Fail::error("OSError", e))?)?;
    let n = rec.anchor;
    let joined = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    let mut s = String::new();
    s += &format!("ANCHOR={n}\nSIGN={joined}\n");
    s += &format!(
        "  run {}..{}: {} posts, {} signed (threshold {}), all at or below the LIB {lib}{}\n",
        a.first,
        rec.last,
        rec.posts,
        ids.len(),
        rec.threshold,
        if lib != given {
            format!(" (the final slots read stop there; the LIB given was {given})")
        } else {
            String::new()
        }
    );
    s += &format!("  witness {}: {checked}\n", wpath.display());
    s += "next, RUNBOOK §7 steps 1 and 4 (executor only; S = the state file, B = a block folder):\n";
    s += &format!("  outbound_host scan --rpc <forwarder> --dir B --from {} --to {}\n", a.first, n + 3);
    s += &format!(
        "  l1sig update --state S --dir B --to {n} --witness {} --out U --elf <ELF_DIR>/outbound_guest_l1sig.bin \
         --image-id <UPDATE_IMAGE_ID>\n",
        wbin.map_or_else(|| "<w.bin: run again with --witness-bin>".to_string(), |p| p.display().to_string())
    );
    s += &format!("  outbound_host update --failsafe --no-exec --rpc <forwarder> --dir B --state S --to {n} --out UH\n");
    s += "  cmp UH/journal.hex U/vault-journal.hex\n";
    out.stdout = s;
    out.merged = Some(doc);
    out.pick = Some(rec);
    Ok(())
}
