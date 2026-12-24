//! `deploy/l1sig-watch.py`'s check, minus argparse: the gate's pending update against the L1's own posts. Read-only;
//! it never contests, proves nothing and holds no key. The output lines, their order and the exit codes are the
//! Python's (0 OK, 1 ALARM, 2 ERROR, 3 INCOMPLETE); the evidence files are byte-equal to the Python's.
//!
//! ALARM when the L1 holds, at a parent of the run (the gate's startParent, then each run post's MsgId), a post by a
//! committee key other than the run's post there; when the pending anchor's block id or hash differs from the L1
//! post with the anchor's MsgId; or when a counted run entry names a key other than the post's signer.
//! INCOMPLETE when a run post or the anchor is not among the posts read, or the read does not cover the L1 without
//! a gap from the gate's start parent post to the tip (see [`coverage`]).

use super::abi::{self, bare, short, Pending, RunEntry};
use super::encode::Post;
use super::gate::Gate;
use super::node::{read_node, PostsDoc, L1};
use super::{floor_div, iso, parse_iso, Fail};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A read above the LIB older than this no longer reaches the tip (the Python's `MAX_AGE`).
pub const MAX_AGE: i64 = 2 * 3600;

/// Where the check's posts come from.
pub enum Source<'a> {
    /// Posts documents already read (the Python's `--posts`), each with the name its errors use.
    Docs(Vec<(String, PostsDoc)>),
    /// The node, read from these final windows up to the LIB (the Python's `--node --slots`).
    Node { l1: &'a mut dyn L1, slots: Vec<(u64, u64)> },
}

/// What a check found.
#[derive(Clone, Debug)]
pub struct CheckOutput {
    /// 0 OK, 1 ALARM, 2 ERROR, 3 INCOMPLETE.
    pub rc: i32,
    /// Every line it printed, stdout then stderr (the Python's `check` in l1sig-watchd.py joins them).
    pub text: String,
    /// The posts documents read (empty when it ended early).
    pub docs: Vec<PostsDoc>,
    /// The evidence files written.
    pub evidence: Vec<PathBuf>,
}

/// A stop during the check: nothing to report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stopped;

/// One alarm of [`judge`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alarm {
    pub what: String,
    pub at: Option<usize>,
    pub post: Option<Post>,
    pub key: Option<String>,
    pub double: bool,
    pub why: Option<String>,
}

fn alarm(what: String) -> Alarm {
    Alarm {
        what,
        at: None,
        post: None,
        key: None,
        double: false,
        why: None,
    }
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "None".to_string(), |x| x.to_string())
}

/// What [`judge`] found: (alarms, unknowns, notes).
pub type Judged = (Vec<Alarm>, Vec<String>, Vec<String>);

/// The run against the posts read -> (alarms, unknowns, notes) (the Python's `judge`).
pub fn judge(p: &Pending, run: &[RunEntry], posts: &[Post], keys: &[String]) -> Result<Judged, Fail> {
    let (mut alarms, mut unknowns, mut notes) = (Vec::new(), Vec::new(), Vec::new());
    let keys: Vec<String> = keys.iter().map(|k| bare(k)).collect();
    let mut by_parent: HashMap<String, Vec<&Post>> = HashMap::new();
    let mut by_msg: HashMap<String, &Post> = HashMap::new();
    for q in posts {
        by_parent.entry(bare(&q.parent)).or_default().push(q);
        by_msg.insert(bare(&q.msg_id), q);
    }
    let mut parent = bare(&p.start_parent);
    for (at, entry) in run.iter().enumerate() {
        let msg = bare(&entry.msg);
        let here: &[&Post] = by_parent.get(&parent).map(Vec::as_slice).unwrap_or(&[]);
        match here.iter().find(|q| bare(&q.msg_id) == msg) {
            None => unknowns.push(format!(
                "run post {at} (MsgId 0x{}…) is not among the posts read",
                short(&msg)
            )),
            Some(q) => {
                if entry.counted() {
                    let idx = entry.index();
                    if idx >= keys.len() || bare(&q.signer) != keys[idx] {
                        alarms.push(alarm(format!(
                            "run post {at} (LEZ {}) is counted for key index {idx}, but the L1 post is signed by 0x{}…",
                            opt(q.lez_block_id),
                            short(&q.signer)
                        )));
                    }
                }
            }
        }
        let counted_key = (entry.counted() && entry.index() < keys.len()).then(|| keys[entry.index()].clone());
        for q in here {
            let signer = bare(&q.signer);
            if bare(&q.msg_id) == msg || !keys.contains(&signer) {
                continue;
            }
            let double = Some(&signer) == counted_key.as_ref();
            let kind = if double {
                "a double post by the run's counted signer (contest ejects the key)"
            } else {
                "a fork: another post at the run's parent (contest opens a dispute)"
            };
            let fin = if q.l1_final_when_read { "final" } else { "NOT final yet" };
            alarms.push(Alarm {
                what: format!(
                    "at run position {at}: L1 post LEZ {} (MsgId 0x{}…, key 0x{}…, {fin}) shares the parent 0x{}…: {kind}",
                    opt(q.lez_block_id),
                    short(&q.msg_id),
                    short(&signer),
                    short(&parent)
                ),
                at: Some(at),
                post: Some((*q).clone()),
                key: Some(signer),
                double,
                why: None,
            });
        }
        parent = msg;
    }
    match by_msg.get(&bare(&p.anchor_msg_id)) {
        None => unknowns.push(format!(
            "the anchor post (MsgId 0x{}…) is not among the posts read",
            short(&p.anchor_msg_id)
        )),
        Some(a) => {
            let id = a.lez_block_id.ok_or_else(|| {
                Fail::error(
                    "TypeError",
                    "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
                )
            })?;
            let hash = a.lez_block_hash.clone().unwrap_or_default();
            if id != p.block_id || bare(&hash) != bare(&p.block_hash) {
                alarms.push(alarm(format!(
                    "the anchor post carries LEZ {id} hash 0x{}…, the gate holds LEZ {} hash 0x{}…",
                    short(&hash),
                    p.block_id,
                    short(&p.block_hash)
                )));
            } else {
                notes.push(format!(
                    "anchor LEZ {} hash 0x{}… matches the L1 post",
                    p.block_id,
                    short(&p.block_hash)
                ));
            }
        }
    }
    Ok((alarms, unknowns, notes))
}

fn final_ranges(doc: &PostsDoc) -> Vec<(u64, u64)> {
    if let Some(r) = doc.read.as_ref().and_then(|r| r.final_.as_ref()) {
        return r.clone();
    }
    // a collect file without a `read` record: its `--slots` GETs
    doc.gets
        .iter()
        .filter_map(|g| {
            let i = g.find("/cryptarchia/blocks?slot_from=")?;
            let rest = &g[i + "/cryptarchia/blocks?slot_from=".len()..];
            let (a, rest) = rest.split_once("&slot_to=")?;
            let b: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if a.is_empty() || !a.bytes().all(|c| c.is_ascii_digit()) || b.is_empty() {
                return None;
            }
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .collect()
}

fn merge(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// -> (problems, summary) (the Python's `coverage`). The read must reach from the gate's start parent post to the
/// L1 tip: final slot ranges without a gap from that post's slot up to the LIB, every block above the LIB (a
/// `read` record with `recent: "all"`) made at most `max_age` seconds ago, and the posts read must chain without a
/// break from the newest one back to the start parent post (a node answer cut short shows as a break).
pub fn coverage(
    docs: &[PostsDoc],
    posts: &[Post],
    start_parent: &str,
    now: i64,
    max_age: i64,
) -> (Vec<String>, String) {
    let mut problems = Vec::new();
    let ranges = merge(docs.iter().flat_map(final_ranges).collect());
    let mut top: Option<&super::node::ReadRecord> = None;
    for d in docs {
        if let Some(r) = d.read.as_ref().filter(|r| r.recent.as_deref() == Some("all")) {
            if top.is_none_or(|t| r.tip_slot.unwrap_or(0) > t.tip_slot.unwrap_or(0)) {
                top = Some(r);
            }
        }
    }
    let by_msg: HashMap<String, &Post> = posts.iter().map(|p| (bare(&p.msg_id), p)).collect();
    let start = by_msg.get(&bare(start_parent)).copied();
    let got = if ranges.is_empty() {
        "none".to_string()
    } else {
        ranges
            .iter()
            .map(|(a, b)| format!("{a}..{b}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut summary = format!("final slots read: {got}");
    let lost: Vec<String> = docs
        .iter()
        .flat_map(|d| {
            d.unreachable
                .iter()
                .map(|u| u.id.clone().unwrap_or_else(|| "?".to_string()))
        })
        .collect();
    if let Some(first) = lost.first() {
        problems.push(format!(
            "{} block(s) the node did not serve (first 0x{}…): read again",
            lost.len(),
            first.chars().take(16).collect::<String>()
        ));
    }
    if let Some(t) = top {
        let at = t.at.clone().unwrap_or_else(|| "?".to_string());
        summary += &format!(
            "; {} above the LIB (slot {}, {} blocks) to the tip (slot {}), read {at}",
            if lost.is_empty() {
                "every block"
            } else {
                "the blocks it got"
            },
            opt(t.lib_slot),
            t.blocks.map_or_else(|| "?".to_string(), |b| b.to_string()),
            opt(t.tip_slot),
        );
        let age = t.at.as_deref().and_then(parse_iso).map(|a| now - a);
        if age.is_none_or(|a| a > max_age) {
            problems.push(format!(
                "the read above the LIB was made at {}, {} min ago (more than {}): run with --node",
                opt(t.at.clone()),
                age.map_or_else(|| "?".to_string(), |a| floor_div(a, 60).to_string()),
                max_age / 60
            ));
        }
    } else {
        problems.push(
            "no read of the blocks above the LIB (the last ~8 h on the public testnet): a conflicting post there would \
             be missed; run with --node"
                .to_string(),
        );
    }
    let Some(start) = start else {
        problems.push(format!(
            "the gate's start parent post (MsgId 0x{}…) is not among the posts read: read from its slot",
            short(start_parent)
        ));
        return (problems, summary);
    };
    let above_lib = top.is_some_and(|t| start.l1_slot > t.lib_slot.unwrap_or(0));
    if !above_lib {
        let s0 = start.l1_slot;
        let need = match top {
            Some(t) => t.lib_slot.unwrap_or(0),
            None => ranges.iter().map(|r| r.1).max().unwrap_or(s0),
        };
        let span = ranges.iter().find(|(a, b)| *a <= s0 && s0 <= *b);
        if span.is_none_or(|s| s.1 < need) {
            let frm = span.map_or(s0, |s| s.1 + 1);
            problems.push(format!(
                "final slots {frm}..{need} were not read (from the start parent post at slot {s0} to the LIB): add \
                 --slots {frm}:{need}"
            ));
        }
    }
    let Some(newest) = posts.iter().fold(None::<&Post>, |m, p| match m {
        Some(m) if m.l1_slot >= p.l1_slot => Some(m),
        _ => Some(p),
    }) else {
        return (problems, summary);
    };
    let mut cur = newest;
    let mut seen = HashSet::new();
    while bare(&cur.msg_id) != bare(start_parent) {
        let nxt = by_msg.get(&bare(&cur.parent));
        if nxt.is_none() || seen.contains(&bare(&cur.msg_id)) {
            problems.push(format!(
                "the posts read break: LEZ {} (L1 slot {}) has a parent (0x{}…) that was not read, so blocks between \
                 the start parent post and it are missing",
                opt(cur.lez_block_id),
                cur.l1_slot,
                short(&cur.parent)
            ));
            return (problems, summary);
        }
        seen.insert(bare(&cur.msg_id));
        cur = nxt.copied().unwrap_or(cur);
    }
    summary += &format!(
        "; posts chain from the start parent post to the newest read (LEZ {}, slot {})",
        opt(newest.lez_block_id),
        newest.l1_slot
    );
    (problems, summary)
}

/// Splits post alarms the gate has already acted on (contest would revert): a key already ejected (NotAMember),
/// or a fork alarm this key has already raised in this epoch (AlarmSpent) -> (still to act on, handled).
pub fn handled(gate: &Gate<'_>, alarms: Vec<Alarm>) -> Result<(Vec<Alarm>, Vec<Alarm>), Fail> {
    let (mut act, mut done) = (Vec::new(), Vec::new());
    let mut epoch: Option<u64> = None;
    for mut x in alarms {
        let Some(key) = x.key.clone() else {
            act.push(x);
            continue;
        };
        if gate.uint(abi::SEL_EJECTED, &key)? != 0 {
            x.why = Some("its key is already ejected (contest reverts NotAMember)".to_string());
            done.push(x);
            continue;
        }
        if !x.double {
            let e = match epoch {
                Some(e) => e,
                None => {
                    let e = gate.uint(abi::SEL_EPOCH, "")?;
                    epoch = Some(e);
                    e
                }
            };
            if u128::from(gate.uint(abi::SEL_ALARM_EPOCH, &key)?) == u128::from(e) + 1 {
                x.why = Some(
                    "this key already raised its fork alarm in this epoch (contest reverts AlarmSpent)".to_string(),
                );
                done.push(x);
                continue;
            }
        }
        act.push(x);
    }
    Ok((act, done))
}

#[derive(Serialize)]
struct EvidencePost<'a> {
    era: Option<String>,
    tx: &'a str,
    sig: &'a str,
}

#[derive(Serialize)]
struct Evidence<'a> {
    kind: &'a str,
    post: EvidencePost<'a>,
    note: &'a str,
}

/// The aux guest's `post` witness for the gate's contest, byte-equal to what `l1sig-watch.py` writes
/// (`json.dump(…, indent=1)`, keys in its order, no newline at the end).
pub fn evidence_json(post: &Post, era: &str) -> String {
    // the Python's `bare(era) or None`: the gate's era word, None only when empty
    let era = bare(era);
    let era = (!era.is_empty()).then_some(era);
    let ev = Evidence {
        kind: "post",
        post: EvidencePost {
            era,
            tx: &post.tx,
            sig: &post.signature,
        },
        note: "REAL post of the channel, from l1sig-watch.py: the aux guest's post witness for the gate's contest",
    };
    let mut out = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut out, fmt);
    ev.serialize(&mut ser).expect("serializing strings cannot fail");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

/// The parameters of one check.
pub struct CheckArgs<'a> {
    pub gate: &'a Gate<'a>,
    pub now: i64,
    /// The submit transaction found earlier (the Python's `--submit-tx`), else searched for.
    pub submit_tx: Option<String>,
    pub lookback: u64,
    /// Where evidence and the posts read go.
    pub out: &'a Path,
}

fn err_out(f: Fail) -> Result<CheckOutput, Stopped> {
    match f {
        Fail::Stopped => Err(Stopped),
        Fail::Error { kind, msg } => Ok(CheckOutput {
            rc: 2,
            text: format!("ERROR: {kind}: {msg}"),
            docs: Vec::new(),
            evidence: Vec::new(),
        }),
    }
}

/// The check (the Python's `main`): `Ok` with its output and exit code, `Err(Stopped)` when the job was asked to
/// stop part way (nothing to report).
pub fn check(a: &CheckArgs<'_>, source: Source<'_>) -> Result<CheckOutput, Stopped> {
    match run(a, source) {
        Ok(out) => Ok(out),
        Err(f) => err_out(f),
    }
}

fn run(a: &CheckArgs<'_>, source: Source<'_>) -> Result<CheckOutput, Fail> {
    let g = a.gate;
    let p = g.pending()?;
    let window = g.contest_window()?;
    if p.accepted_at == 0 {
        return Ok(CheckOutput {
            rc: 0,
            text: "OK: no pending update".to_string(),
            docs: Vec::new(),
            evidence: Vec::new(),
        });
    }
    let left = i128::from(p.accepted_at) + i128::from(window) - i128::from(a.now);
    let left = i64::try_from(left).unwrap_or(i64::MAX);
    let when = if left > 0 {
        format!("contest window closes in {} h {} min", left / 3600, left % 3600 / 60)
    } else {
        format!(
            "contest window CLOSED {} min ago: finalize is open",
            floor_div(-left, 60)
        )
    };
    let keys = g.committee_keys()?;
    let channel = g.word(abi::SEL_CHANNEL)?;
    let era = g.word(abi::SEL_ERA)?;
    let tx = match &a.submit_tx {
        Some(t) => t.clone(),
        None => g.find_submit(&p.journal_digest, a.lookback)?,
    };
    let t = g.transaction(&tx)?;
    let to = t.get("to").and_then(Value::as_str).map(bare);
    if t.is_null() || to.as_deref() != Some(g.address.as_str()) {
        return Err(Fail::error(
            "RuntimeError",
            format!("transaction {tx} is not a call to the gate"),
        ));
    }
    let input = t.get("input").and_then(Value::as_str).unwrap_or("");
    let run = abi::decode_submit_run(input)?;
    if abi::run_hash(&run)? != bare(&p.run_hash) {
        return Err(Fail::error(
            "RuntimeError",
            format!(
                "the run in {tx} is not the pending update's (its hash differs from pending().runHash): a cancelled or \
                 older submit? Give the pending one's submit, or none"
            ),
        ));
    }
    let named: Vec<(String, PostsDoc)> = match source {
        Source::Docs(d) => d,
        Source::Node { l1, slots } => {
            let docs = read_node(l1, &slots, &channel, &era, a.out, &iso(a.now))?;
            // the walk took minutes: the reads below go at a fresh final block
            g.refresh()?;
            docs.into_iter()
                .map(|d| {
                    let name = match d.read.as_ref().and_then(|r| r.final_.as_ref()).and_then(|f| f.first()) {
                        Some((lo, hi)) => format!("watch-posts-{lo}-{hi}.json"),
                        None => "watch-posts-recent.json".to_string(),
                    };
                    (a.out.join(name).display().to_string(), d)
                })
                .collect()
        }
    };
    let mut posts: Vec<Post> = Vec::new();
    let mut seen = HashSet::new();
    let mut docs = Vec::with_capacity(named.len());
    for (path, d) in named {
        if bare(&d.channel) != channel {
            return Err(Fail::error(
                "ValueError",
                format!("{path}: channel {} is not the gate's 0x{channel}", d.channel),
            ));
        }
        if bare(d.era.as_deref().unwrap_or("")) != era {
            return Err(Fail::error(
                "ValueError",
                format!("{path}: era {} is not the gate's 0x{era}", opt(d.era.clone())),
            ));
        }
        for q in &d.posts {
            if seen.insert(q.msg_id.clone()) {
                posts.push(q.clone());
            }
        }
        docs.push(d);
    }
    let (alarms, mut unknowns, notes) = judge(&p, &run, &posts, &keys)?;
    let (alarms, done) = handled(g, alarms)?;
    let d = g.dispute()?;
    let disputed = if d.at != 0 {
        format!(
            "a DISPUTE is open ({}, opened at {}, LEZ {}): finalize reverts Disputed until it is resolved",
            d.kind_name(),
            d.at,
            d.block_id
        )
    } else {
        String::new()
    };
    let (gaps, read) = coverage(&docs, &posts, &p.start_parent, a.now, MAX_AGE);
    unknowns.extend(gaps);
    let gone: Vec<String> = done
        .iter()
        .map(|x| format!("already handled: {}: {}", x.what, x.why.clone().unwrap_or_default()))
        .collect();
    let head = format!(
        "pending update to LEZ {} (submit {tx}), run of {} posts; {when}",
        p.block_id,
        run.len()
    );
    let mut lines = Vec::new();
    let mut evidence = Vec::new();
    let rc = if !alarms.is_empty() {
        lines.push(format!("ALARM: {head}"));
        lines.push(format!("  {read}"));
        if !disputed.is_empty() {
            lines.push(format!("  {disputed}"));
        }
        std::fs::create_dir_all(a.out).map_err(|e| Fail::error("OSError", format!("{}: {e}", a.out.display())))?;
        for x in &alarms {
            lines.push(format!("  ALARM {}", x.what));
            if let (Some(post), Some(at)) = (&x.post, x.at) {
                let path = a.out.join(format!("evidence-{at}-{}.json", short(&post.msg_id)));
                std::fs::write(&path, evidence_json(post, &era))
                    .map_err(|e| Fail::error("OSError", format!("{}: {e}", path.display())))?;
                lines.push(format!(
                    "    evidence {}: prove it with the aux guest (the owner's run), then contest(<its journal>, <its \
                     seal>, <the run above>, {at}) from any account, in time",
                    path.display()
                ));
                evidence.push(path);
            }
        }
        for u in &unknowns {
            lines.push(format!("  also INCOMPLETE: {u}"));
        }
        for x in &gone {
            lines.push(format!("  {x}"));
        }
        1
    } else if !unknowns.is_empty() {
        lines.push(format!("INCOMPLETE: {head}"));
        lines.push(format!("  {read}"));
        if !disputed.is_empty() {
            lines.push(format!("  {disputed}"));
        }
        for u in &unknowns {
            lines.push(format!("  {u}"));
        }
        for x in &gone {
            lines.push(format!("  {x}"));
        }
        3
    } else {
        lines.push(if disputed.is_empty() {
            format!("OK: {head}")
        } else {
            format!("OK, but {disputed}: {head}")
        });
        if gone.is_empty() {
            lines.push(format!(
                "  every run post is the L1's post at its parent; no other committee post at any of them ({} posts read)",
                posts.len()
            ));
        } else {
            lines.push(format!(
                "  every run post is the L1's post at its parent; other committee posts at some, all already contested \
                 ({} posts read):",
                posts.len()
            ));
            for x in &gone {
                lines.push(format!("    {x}"));
            }
        }
        lines.push(format!("  {read}"));
        for n in &notes {
            lines.push(format!("  {n}"));
        }
        0
    };
    Ok(CheckOutput {
        rc,
        text: lines.join("\n"),
        docs,
        evidence,
    })
}
