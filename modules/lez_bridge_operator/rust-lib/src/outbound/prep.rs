//! `outbound_prep`: `deploy/l1sig-updater.py prep` (RUNBOOK §7's withdrawal steps 1-4 for ROUTE=l1sig) as a tick.
//! It reads the gate (through `eth_rpc_module`, at the finality block), decides whether an update is to be
//! prepared, picks it from the channel's final posts (`outbound::pick`, in process), reads the LEZ blocks it
//! covers (JSON-RPC `getBlock`), runs the executor's steps (the operator-installed `outbound_host scan`, `l1sig
//! update` and `outbound_host update --failsafe --no-exec`), checks their journals against the gate and the vault,
//! and writes `ready/<N>/` with NEXT.txt: the owner's proof and submit commands. It proves, signs and sends nothing
//! and holds no key. Same decisions, texts, files and levels as the Python; the differences are listed in
//! OUTBOUND-PREP-PLAN.md.

use super::abi::{self, bare, quantity, words};
use super::gate::{Finality, Gate, GateRpc};
use super::http;
use super::node::{PostsDoc, L1};
use super::pick::{self, PickRecord, PostsSource, PrepArgs};
use super::watch::{save_json, Level};
use super::{iso, Fail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

// selectors from `cast sig` (vault/src/L1SigGate.sol, BridgeVault.sol), as deploy/l1sig-updater.py
pub const SEL_CHECKPOINT: &str = "6d1d2342"; // checkpointMsg()
pub const SEL_UPDATE_IMAGE: &str = "872109a5"; // UPDATE_IMAGE_ID()
pub const SEL_CFG: &str = "58d4e3c1"; // CFG_ID()
pub const SEL_VAULT: &str = "411557d1"; // VAULT()
pub const SEL_G2STATE: &str = "fd64db0a"; // g2State() (the vault)
pub const SEL_COMMITTEE: &str = "609d4544"; // committeeHash()
pub const SEL_THRESHOLD: &str = "4dd0a0c9"; // committeeThreshold()
pub const SEL_PREV_ERA: &str = "40fb3eb3"; // prevEra()
pub const SEL_TIP_HASH: &str = "bd0cd725"; // checkpointTipHash()
/// L1SigGate.Tail: the gate journal is the vault journal then these 608 bytes.
pub const TAIL_WORDS: usize = 19;
/// The prep's refusals that only mean "not final yet": wait for the next tick. Any other refusal pages.
pub const WAIT_MARKS: [&str; 4] =
    ["wait for the LIB", "above the LIB", "no final post at or after", "no post carries LEZ block"];
/// `prep/<time>/` folders kept (the Python keeps all).
pub const KEEP_RUNS: usize = 8;
/// Pause between two LEZ block reads.
pub const LEZ_PAUSE: Duration = Duration::from_millis(100);
/// One `getBlock`'s budget.
pub const LEZ_TIMEOUT: Duration = Duration::from_secs(60);
/// The Python's `STEP_TIMEOUT`.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(4 * 3600);

/// The first update's state file and blocks (`l1sig-updater.py set-genesis --tip --state [--blocks]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Genesis {
    pub tip: u64,
    pub state: PathBuf,
    pub blocks: Option<PathBuf>,
}

/// What a tick needs from the job's config (`jobs.outbound_prep`).
#[derive(Clone, Debug, PartialEq)]
pub struct PrepConfig {
    pub gate: String,
    pub node_url: String,
    pub lez_rpc: String,
    pub outbound_host: PathBuf,
    pub l1sig: PathBuf,
    pub elf: Option<PathBuf>,
    pub genesis: Option<Genesis>,
    /// `set-genesis --msg --slot`: the checkpoint post's MsgId and L1 slot.
    pub start_msg: Option<(String, u64)>,
    pub start_slot: Option<u64>,
    pub cover: Option<u64>,
    pub min_hours: f64,
    pub step_timeout: Duration,
    pub finality: Finality,
    /// outbound_watch's folder (the Python's `--watch-dir`): its anchors give the checkpoint post's slot.
    pub watch_dir: Option<PathBuf>,
    pub rpc_pause: Duration,
}

/// `state.json` (the Python's `st`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepState {
    #[serde(default)]
    pub anchors: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tip_changed_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_once: Option<bool>,
}

/// `status.json`, in the Python's key order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Info {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_tip: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_msg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<u64>,
}

#[derive(Serialize)]
struct Status<'a> {
    at: String,
    level: &'static str,
    line: &'a str,
    #[serde(flatten)]
    info: &'a Info,
}

/// Where the tick takes the channel's posts from.
pub enum PrepPosts<'a> {
    /// The node (the job).
    Node(&'a mut dyn L1),
    /// Posts documents final at `lib` (the Python's `--posts F --lib SLOT`: rehearsals and tests).
    Docs { docs: Vec<(String, PostsDoc)>, lib: u64 },
}

/// LEZ blocks by id, raw (what `getBlock` answers, base64-decoded).
pub trait LezBlocks {
    fn get_block(&mut self, id: u64) -> Result<Vec<u8>, Fail>;
}

/// How a step ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepEnd {
    /// Its exit code (minus the signal, as Python's `returncode`, when a signal ended it) and its output.
    Exited { code: i32, output: String },
    TimedOut,
}

/// The executor's steps. [`ProcessSteps`] is the real one.
pub trait Steps {
    /// Whether `bin` may be run (a regular executable file its group and others cannot write).
    fn check(&self, bin: &Path) -> Result<(), String>;
    /// Runs `argv` (`argv[0]` the binary, no shell), its stdout and stderr appended to `log`.
    fn run(&mut self, argv: &[String], log: &Path, timeout: Duration) -> Result<StepEnd, Fail>;
}

/// What a tick decided.
#[derive(Clone, Debug, PartialEq)]
pub struct TickOut {
    pub level: Level,
    pub line: String,
    pub status: Value,
    /// Whether to raise an `alarm` event: on a page, and on a level that changed.
    pub alert: bool,
}

/// Why the tick stopped early.
enum Halt {
    Page(String),
    Stopped,
}

fn page(line: impl Into<String>) -> Halt {
    Halt::Page(line.into())
}

fn path_s(p: &Path) -> String {
    p.display().to_string()
}

fn basename(p: &str) -> String {
    Path::new(p).file_name().map_or_else(|| p.to_string(), |n| n.to_string_lossy().into_owned())
}

pub fn load_state(dir: &Path) -> PrepState {
    std::fs::read(dir.join("state.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_state(dir: &Path, st: &PrepState) -> Result<(), Halt> {
    save_json(&dir.join("state.json"), st).map_err(|e| page(format!("writing {}/state.json: {e}", dir.display())))
}

fn read_json(p: &Path) -> Option<Value> {
    std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// `%Y%m%dT%H%M%SZ` of a Unix time (the prep folder's name).
fn stamp(now: i64) -> String {
    iso(now).replace(['-', ':'], "")
}

/// The ready updates for the checkpoint: `ready/<N>/pick.json` with `from` = `first`, sorted (dot names skipped,
/// as the Python's glob skips them).
fn ready_for(dir: &Path, first: u64) -> Vec<(PathBuf, u64)> {
    let mut names: Vec<String> = std::fs::read_dir(dir.join("ready"))
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    names
        .into_iter()
        .filter(|n| !n.starts_with('.'))
        .filter_map(|n| {
            let d = dir.join("ready").join(n);
            let p = read_json(&d.join("pick.json"))?;
            (p.get("from").and_then(Value::as_u64) == Some(first))
                .then(|| (d, p.get("anchor").and_then(Value::as_u64).unwrap_or_default()))
        })
        .collect()
}

/// The checkpoint post's L1 slot: this job's anchors, outbound_watch's, then `start_slot` (the Python's
/// `start_slot`).
fn start_slot(cfg: &PrepConfig, st: &PrepState, msg: &str) -> Option<u64> {
    if let Some(s) = st.anchors.get(msg) {
        return Some(*s);
    }
    if let Some(w) = &cfg.watch_dir {
        let ws = super::watch::load_state(w);
        if let Some(s) = ws.anchors.get(msg) {
            return Some(*s);
        }
    }
    cfg.start_slot
}

/// The anchor post's MsgId and L1 slot among the prep's merged posts (the Python's `anchor_post`).
fn anchor_post(pd: &Path, anchor: u64) -> Option<(String, u64)> {
    let d = read_json(&pd.join("posts.json"))?;
    d.get("posts")?.as_array()?.iter().find_map(|p| {
        (p.get("lez_block_id").and_then(Value::as_u64) == Some(anchor))
            .then(|| Some((bare(p.get("msg_id")?.as_str()?), p.get("l1_slot")?.as_u64()?)))
            .flatten()
    })
}

fn copy_missing(src: &Path, dst: &Path) -> std::io::Result<bool> {
    if dst.exists() {
        return Ok(false);
    }
    let tmp = dst.with_extension("tmp");
    std::fs::copy(src, &tmp)?;
    std::fs::rename(&tmp, dst)?;
    Ok(true)
}

/// `set-genesis` as config: the state file and block files copied where missing (never over one), the start post's
/// slot recorded.
fn apply_genesis(dir: &Path, cfg: &PrepConfig, st: &mut PrepState) -> Result<(), Halt> {
    if let Some((msg, slot)) = &cfg.start_msg {
        st.anchors.insert(bare(msg), *slot);
    }
    let Some(g) = &cfg.genesis else { return Ok(()) };
    let states = dir.join("states");
    std::fs::create_dir_all(&states).map_err(|e| page(format!("{}: {e}", states.display())))?;
    copy_missing(&g.state, &states.join(format!("{}.bin", g.tip)))
        .map_err(|e| page(format!("the genesis state file {}: {e}", g.state.display())))?;
    if let Some(b) = &g.blocks {
        let blocks = dir.join("blocks");
        std::fs::create_dir_all(&blocks).map_err(|e| page(format!("{}: {e}", blocks.display())))?;
        let rd = std::fs::read_dir(b).map_err(|e| page(format!("the genesis blocks {}: {e}", b.display())))?;
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with("block-") && n.ends_with(".bin") {
                copy_missing(&e.path(), &blocks.join(&n))
                    .map_err(|x| page(format!("the genesis block {}: {x}", e.path().display())))?;
            }
        }
    }
    Ok(())
}

fn last_line(out: &str) -> String {
    out.trim().lines().last().unwrap_or("").chars().take(300).collect()
}

/// One step, as the Python's `run`: `$ cmd` then its output in `log`; a non-zero exit, a timeout or a binary that
/// cannot start pages.
fn run_step(steps: &mut dyn Steps, argv: &[String], log: &Path, timeout: Duration) -> Result<String, Halt> {
    let name = basename(&argv[0]);
    let mut f = std::fs::File::create(log).map_err(|e| page(format!("{}: {e}", log.display())))?;
    writeln!(f, "$ {}", argv.join(" ")).map_err(|e| page(format!("{}: {e}", log.display())))?;
    drop(f);
    match steps.run(argv, log, timeout) {
        Err(Fail::Stopped) => Err(Halt::Stopped),
        Err(Fail::Error { msg, .. }) => {
            Err(page(format!("{name} {} could not start: {msg} (log {})", argv[1], log.display())))
        }
        Ok(StepEnd::TimedOut) => Err(page(format!("{name} ran past {} s (log {})", timeout.as_secs(), log.display()))),
        Ok(StepEnd::Exited { code: 0, output }) => Ok(output),
        Ok(StepEnd::Exited { code, output }) => Err(page(format!(
            "{name} {} failed (exit {code}): {} (log {})",
            argv.get(1).map_or("", String::as_str),
            last_line(&output),
            log.display()
        ))),
    }
}

fn read_text(p: &Path, work: &Path) -> Result<String, Halt> {
    std::fs::read_to_string(p)
        .map(|s| s.trim().to_lowercase())
        .map_err(|e| page(format!("the steps wrote no readable {} ({e}) ({})", p.display(), work.display())))
}

fn gate_error(e: Fail) -> Halt {
    match e {
        Fail::Stopped => Halt::Stopped,
        e => page(format!("ERROR reading the gate: {e}")),
    }
}

/// A 256-bit word as a number for the texts: decimal when it fits in 64 bits (the Python's `int(x, 16)`).
fn num_text(w: &str) -> String {
    match quantity(w) {
        Ok(n) => n.to_string(),
        Err(_) => format!("0x{}", w.trim_start_matches('0')),
    }
}

fn num_eq(w: &str, n: u64) -> bool {
    quantity(w).is_ok_and(|x| x == n)
}

/// L1SigGate.submit's checks of the journal tail (`_checkTail`, the signer bitmap), against the gate read at a
/// fresh finality block (the Python's `check_tail`).
#[allow(clippy::too_many_arguments)]
fn check_tail(
    gate: &Gate<'_>,
    t: &[String],
    n: u64,
    channel: &str,
    era: &str,
    ct: u64,
    cm: &str,
    work: &Path,
) -> Result<(), Halt> {
    gate.refresh().map_err(gate_error)?;
    let committee = gate.word(SEL_COMMITTEE).map_err(gate_error)?;
    let threshold = gate.uint(SEL_THRESHOLD, "").map_err(gate_error)?;
    let kw = words(&gate.call(abi::SEL_KEYS, "").map_err(gate_error)?).map_err(gate_error)?;
    let size = quantity(kw.get(1).ok_or_else(|| gate_error(Fail::error("IndexError", "list index out of range")))?)
        .map_err(gate_error)?;
    let prev_era = gate.word(SEL_PREV_ERA).map_err(gate_error)?;
    let tip_hash = gate.word(SEL_TIP_HASH).map_err(gate_error)?;
    let mut bad = Vec::new();
    if !(t[0] == committee && num_eq(&t[1], threshold) && num_eq(&t[2], size)) {
        bad.push(format!(
            "its committee 0x{}, threshold {}, {} keys are not the gate's 0x{committee}, {threshold}, {size} \
             (WrongCommittee: is the committee read's config tip right?)",
            t[0],
            num_text(&t[1]),
            num_text(&t[2])
        ));
    }
    if t[5] != channel {
        bad.push(format!("its channel 0x{} is not the gate's CHANNEL_ID() 0x{channel} (WrongChannel)", t[5]));
    }
    if !(t[6] == era || (t[6] == prev_era && t[14] == era)) {
        bad.push(format!("its era 0x{} (last 0x{}) does not fit the gate's era() 0x{era} (WrongEra)", t[6], t[14]));
    }
    if !(t[11] == cm && num_eq(&t[12], ct) && t[13] == tip_hash) {
        bad.push(format!(
            "it starts at 0x{} / LEZ {}, not the gate's checkpoint 0x{cm} / LEZ {ct} (WrongStart)",
            t[11],
            num_text(&t[12])
        ));
    }
    let bitmap = abi::unhex32(&t[3]).unwrap_or([0xff; 32]);
    let ones: u32 = bitmap.iter().map(|b| b.count_ones()).sum();
    // bit i of the big-endian word: byte 31 - i / 8, bit i % 8
    let above = (0..256u64).any(|i| i >= size && bitmap[31 - (i / 8) as usize] >> (i % 8) & 1 == 1);
    if u64::from(ones) < threshold || above {
        let h = t[3].trim_start_matches('0');
        bad.push(format!(
            "its signers 0x{} are not {threshold} of the {size} keys (BadSignerBitmap)",
            if h.is_empty() { "0" } else { h }
        ));
    }
    if !num_eq(&t[7], n) {
        bad.push(format!("its anchor is LEZ {}, not the picked {n}", num_text(&t[7])));
    }
    if bad.is_empty() {
        Ok(())
    } else {
        Err(page(format!(
            "the update to LEZ {n} would be refused at submit: {} ({}): do not prove it",
            bad.join("; "),
            work.display()
        )))
    }
}

struct Run<'a, 'b> {
    dir: &'a Path,
    cfg: &'a PrepConfig,
    rpc: &'a dyn GateRpc,
    lez: &'a mut dyn LezBlocks,
    steps: &'a mut dyn Steps,
    stop: &'a AtomicBool,
    now: i64,
    /// The prep folder this tick made (removed again when the tick is stopped).
    work: Option<PathBuf>,
    posts: Option<PrepPosts<'b>>,
}

impl Run<'_, '_> {
    fn prep(&mut self) -> Result<(Level, String, Info), Halt> {
        let (dir, cfg) = (self.dir, self.cfg);
        let mut st = load_state(dir);
        apply_genesis(dir, cfg, &mut st)?;
        let gate = Gate::open(self.rpc, &cfg.gate, cfg.finality, cfg.rpc_pause, self.stop).map_err(gate_error)?;
        let read = || -> Result<_, Fail> {
            let p = gate.pending()?;
            let halted = gate.halted()?;
            let disputed = quantity(&gate.word(abi::SEL_DISPUTE)?)?;
            let ct = gate.checkpoint_tip()?;
            let cm = gate.word(SEL_CHECKPOINT)?;
            let channel = gate.word(abi::SEL_CHANNEL)?;
            let era = gate.word(abi::SEL_ERA)?;
            let image = gate.word(SEL_UPDATE_IMAGE)?;
            let cfg_id = gate.word(SEL_CFG)?;
            let vault = format!("0x{}", &gate.word(SEL_VAULT)?[24..]);
            let g2 = gate.word_of(&vault, SEL_G2STATE)?;
            Ok((p, halted, disputed, ct, cm, channel, era, image, cfg_id, g2))
        };
        let (p, halted, disputed, ct, cm, channel, era, image, cfg_id, g2) = read().map_err(gate_error)?;
        if st.tip != Some(ct) {
            st.tip = Some(ct);
            st.tip_changed_at = Some(self.now);
        }
        let info = Info { checkpoint_tip: Some(ct), checkpoint_msg: Some(format!("0x{cm}")), ..Info::default() };
        save_state(dir, &st)?;
        if halted != 0 {
            return Ok((Level::Ok, "the gate is halted: nothing to prepare".into(), info));
        }
        if disputed != 0 {
            return Ok((Level::Ok, "a dispute is open on the gate: nothing to prepare until it is resolved".into(), info));
        }
        if p.accepted_at != 0 {
            return Ok((
                Level::Ok,
                format!("an update to LEZ {} is pending: nothing to prepare until it is finalized", p.block_id),
                info,
            ));
        }
        let first = ct + 1;
        if let Some((d, n)) = ready_for(dir, first).pop() {
            return Ok((
                Level::Warn,
                format!(
                    "the update to LEZ {n} (from {first}) is ready to prove: the owner's step, {}",
                    d.join("NEXT.txt").display()
                ),
                Info { ready: Some(path_s(&d)), ..info },
            ));
        }
        let age = self.now - st.tip_changed_at.unwrap_or(self.now);
        if (age as f64) < cfg.min_hours * 3600.0 && st.prepared_once == Some(true) {
            return Ok((
                Level::Ok,
                format!(
                    "the checkpoint (LEZ {ct}) moved {} h ago: the next update waits for {} h",
                    age.div_euclid(3600),
                    cfg.min_hours
                ),
                info,
            ));
        }
        let state = dir.join("states").join(format!("{ct}.bin"));
        if !state.exists() {
            return Err(page(format!(
                "no state file for the checkpoint LEZ {ct} ({}): configure jobs.outbound_prep.genesis for the first \
                 update, else the ready folder of the update that reached {ct} kept it",
                state.display()
            )));
        }
        for b in [&cfg.outbound_host, &cfg.l1sig] {
            self.steps.check(b).map_err(|e| page(format!("the step binary {}: {e}", b.display())))?;
        }
        let work = dir.join("prep").join(stamp(self.now));
        if !work.exists() {
            std::fs::create_dir_all(&work).map_err(|e| page(format!("{}: {e}", work.display())))?;
            self.work = Some(work.clone());
        }
        let pd = work.join("p");

        // 2-3: the pick and the witness, in process (l1sig-update-prep.py)
        let mut cmd = format!("$ l1sig-update-prep --from {first} --checkpoint-msg 0x{cm} --out {}", pd.display());
        let source = match self.posts.take().expect("one prep per tick") {
            PrepPosts::Docs { docs, lib } => {
                for (p, _) in &docs {
                    cmd += &format!(" --posts {p}");
                }
                cmd += &format!(" --lib {lib}");
                PostsSource::Docs { docs, lib }
            }
            PrepPosts::Node(l1) => {
                let Some(s) = start_slot(cfg, &st, &cm) else {
                    return Err(page(format!(
                        "the checkpoint post 0x{cm}'s L1 slot is unknown: configure jobs.outbound_prep.start_msg \
                         {{\"msg\": \"0x{cm}\", \"slot\": <its slot>}}, or start_slot"
                    )));
                };
                cmd += &format!(" --node {} --slots {s}:{s} --channel {channel} --era {era}", cfg.node_url);
                PostsSource::Node { l1, slots: vec![(s, s)], channel: channel.clone(), era: era.clone() }
            }
        };
        if let Some(c) = cfg.cover {
            cmd += &format!(" --cover {c}");
        }
        cmd += " (in process)\n";
        let log = work.join("prep.log");
        let args =
            PrepArgs { first, checkpoint_msg: Some(format!("0x{cm}")), cover: cfg.cover, out: pd.clone(), check: true };
        let out = pick::prep_main(&args, source).ok_or(Halt::Stopped)?;
        let text = format!("{cmd}{}{}", out.stdout, out.stderr);
        std::fs::write(&log, &text).map_err(|e| page(format!("{}: {e}", log.display())))?;
        if out.rc != 0 {
            let line = format!(
                "l1sig-update-prep failed (exit {}): {} (log {})",
                out.rc,
                last_line(&format!("{}{}", out.stdout, out.stderr)),
                log.display()
            );
            if text.contains("REFUSED") && WAIT_MARKS.iter().any(|m| text.contains(m)) {
                return Ok((Level::Ok, format!("no update to prepare yet ({line})"), info));
            }
            return Err(page(line));
        }
        let pk: Option<PickRecord> = read_json(&pd.join("pick.json")).and_then(|v| serde_json::from_value(v).ok());
        let Some(pk) = pk.filter(|p| p.from == first) else {
            return Err(page(format!("the prep wrote no pick for {first} ({})", pd.display())));
        };
        let n = pk.anchor;

        // 1: the LEZ blocks CT+1 .. N+3, then outbound_host scan over them (cached: it reads no network)
        let blocks = dir.join("blocks");
        std::fs::create_dir_all(&blocks).map_err(|e| page(format!("{}: {e}", blocks.display())))?;
        for id in first..=n + 3 {
            let p = blocks.join(format!("block-{id}.bin"));
            if p.exists() {
                continue;
            }
            let b = match self.lez.get_block(id) {
                Ok(b) => b,
                Err(Fail::Stopped) => return Err(Halt::Stopped),
                Err(e) => {
                    return Err(page(format!(
                        "LEZ block {id} could not be read from {}: {e} ({})",
                        cfg.lez_rpc,
                        work.display()
                    )))
                }
            };
            let tmp = p.with_extension("tmp");
            std::fs::write(&tmp, &b)
                .and_then(|()| std::fs::rename(&tmp, &p))
                .map_err(|e| page(format!("{}: {e}", p.display())))?;
        }
        let s = |p: &Path| path_s(p);
        let host = s(&cfg.outbound_host);
        let to = timeout_of(cfg);
        run_step(
            self.steps,
            &[host.clone(), "scan".into(), "--dir".into(), s(&blocks), "--from".into(), first.to_string(), "--to".into(), (n + 3).to_string()],
            &work.join("scan.log"),
            to,
        )?;

        // 4: the executor, no proof: the guest and outbound_host from the checkpoint's state file
        let (u, uh) = (work.join("u"), work.join("uh"));
        let mut g = vec![
            s(&cfg.l1sig),
            "update".into(),
            "--state".into(),
            s(&state),
            "--dir".into(),
            s(&blocks),
            "--to".into(),
            n.to_string(),
            "--witness".into(),
            s(&pd.join("w.bin")),
            "--out".into(),
            s(&u),
        ];
        if let Some(e) = &cfg.elf {
            g.extend([String::from("--elf"), s(e), "--image-id".into(), format!("0x{image}")]);
        }
        run_step(self.steps, &g, &work.join("guest.log"), to)?;
        run_step(
            self.steps,
            &[
                host,
                "update".into(),
                "--failsafe".into(),
                "--no-exec".into(),
                "--dir".into(),
                s(&blocks),
                "--state".into(),
                s(&state),
                "--to".into(),
                n.to_string(),
                "--out".into(),
                s(&uh),
            ],
            &work.join("host.log"),
            to,
        )?;
        let vj = read_text(&u.join("vault-journal.hex"), &work)?;
        let hj = read_text(&uh.join("journal.hex"), &work)?;
        if bare(&vj) != bare(&hj) {
            return Err(page(format!(
                "the guest's vault journal and outbound_host's differ ({}): do not prove it",
                work.display()
            )));
        }
        // an ABI-encoded struct with dynamic members: word 0 its offset, then cfgId, prevState, newState
        let jw = words(&vj).map_err(|e| page(format!("the guest's vault journal: {e} ({})", work.display())))?;
        if jw.len() < 3 {
            return Err(page(format!("the guest's vault journal has {} words ({})", jw.len(), work.display())));
        }
        if jw[1] != cfg_id {
            return Err(page(format!(
                "the journal's cfgId 0x{} is not the gate's CFG_ID() 0x{cfg_id} ({})",
                jw[1],
                work.display()
            )));
        }
        if jw[2] != g2 {
            return Err(page(format!(
                "the journal's prevState 0x{} is not the vault's g2State() 0x{g2}: the state file {} is not the \
                 vault's ({})",
                jw[2],
                state.display(),
                work.display()
            )));
        }
        let gj = bare(&read_text(&u.join("journal.hex"), &work)?);
        let v = bare(&vj);
        if !gj.starts_with(&v) || gj.len() != v.len() + 64 * TAIL_WORDS {
            return Err(page(format!(
                "the guest's journal is not its vault journal and the gate's {}-byte tail ({})",
                32 * TAIL_WORDS,
                work.display()
            )));
        }
        let tail = words(&gj[v.len()..]).map_err(|e| page(format!("the guest's journal tail: {e} ({})", work.display())))?;
        check_tail(&gate, &tail, n, &channel, &era, ct, &cm, &work)?;

        // ready/<N>/, built beside and renamed into place
        let ready = dir.join("ready");
        let out = ready.join(format!("{n:012}"));
        let tmp = ready.join(format!(".tmp-{n:012}"));
        let io = |e: std::io::Error| page(format!("writing {}: {e}", out.display()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(io)?;
        for (src, name) in [
            (u.join("journal.hex"), "journal.hex"),
            (u.join("vault-journal.hex"), "vault-journal.hex"),
            (u.join("run.txt"), "run.txt"),
            (pd.join("w.bin"), "w.bin"),
            (uh.join("next-state.bin"), "next-state.bin"),
            (pd.join("pick.json"), "pick.json"),
        ] {
            std::fs::copy(&src, tmp.join(name)).map_err(|e| {
                page(format!("the steps wrote no {} ({e}) ({})", src.display(), work.display()))
            })?;
        }
        let name = format!("update-{first}-{n}");
        let (o, stp, blk, gate_addr) = (path_s(&out), path_s(&state), path_s(&blocks), &cfg.gate);
        let next = format!(
            "Update LEZ {first}..{n} (anchor {n}, {} posts, {} signers), prepared {}.
Executor checks passed: guest vault journal = outbound_host's; cfgId = the gate's; prevState = the vault's g2State();
the journal's tail passes the gate's submit checks (committee, channel, era, start, signers) read now.
The owner's steps (RUNBOOK §7 steps 5-7):
  5. proof (Colab GPU): lez-bridge/outbound-l1sig/colab-prove.sh update {stp} {blk} {n} {o}/w.bin {name}
  6. submit:  cast send {gate_addr} 'submit(bytes,bytes,(uint256,bytes32)[])' \"$(cat {o}/journal.hex)\" <out/{name}/wrap/seal.hex> \"$(cat {o}/run.txt)\"
  7. watch:   deploy/l1sig-watchd.py (its timer), then after the window and an OK:
              cast send {gate_addr} 'finalize(bytes)' \"$(cat {o}/vault-journal.hex)\"
",
            pk.posts,
            pk.signers.len(),
            iso(self.now)
        );
        std::fs::write(tmp.join("NEXT.txt"), next).map_err(io)?;
        let states = dir.join("states");
        std::fs::create_dir_all(&states).map_err(io)?;
        let ns = states.join(format!("{n}.bin"));
        std::fs::copy(uh.join("next-state.bin"), ns.with_extension("tmp"))
            .and_then(|_| std::fs::rename(ns.with_extension("tmp"), &ns))
            .map_err(io)?;
        if out.exists() {
            std::fs::remove_dir_all(&out).map_err(io)?;
        }
        std::fs::rename(&tmp, &out).map_err(io)?;
        if let Some((msg, slot)) = anchor_post(&pd, n) {
            st.anchors.insert(msg, slot);
        }
        st.prepared_once = Some(true);
        save_state(dir, &st)?;
        Ok((
            Level::Warn,
            format!(
                "the update to LEZ {n} (from {first}, {} posts) is ready to prove: the owner's step, {o}/NEXT.txt",
                pk.posts
            ),
            Info { ready: Some(o.clone()), anchor: Some(n), ..info },
        ))
    }
}

fn timeout_of(cfg: &PrepConfig) -> Duration {
    if cfg.step_timeout.is_zero() {
        STEP_TIMEOUT
    } else {
        cfg.step_timeout
    }
}

/// Removes the oldest `prep/<time>/` folders beyond [`KEEP_RUNS`].
fn prune(dir: &Path) {
    let p = dir.join("prep");
    let mut names: Vec<String> = std::fs::read_dir(&p)
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.sort();
    let extra = names.len().saturating_sub(KEEP_RUNS);
    for n in &names[..extra] {
        let _ = std::fs::remove_dir_all(p.join(n));
    }
}

/// One prep tick on `dir` (the Python's `main(["prep", ...])` past its arguments): `None` when stopped part way
/// (nothing recorded: no status, alarm or log line, no ready folder, and the tick's prep folder removed).
#[allow(clippy::too_many_arguments)]
pub fn tick(
    dir: &Path,
    cfg: &PrepConfig,
    rpc: &dyn GateRpc,
    posts: PrepPosts<'_>,
    lez: &mut dyn LezBlocks,
    steps: &mut dyn Steps,
    stop: &AtomicBool,
    now: i64,
) -> Option<TickOut> {
    let _ = std::fs::create_dir_all(dir);
    let prev = std::fs::read_to_string(dir.join("alarm")).ok().map(|s| Level::parse(s.trim()));
    let mut r = Run { dir, cfg, rpc, lez, steps, stop, now, work: None, posts: Some(posts) };
    let res = r.prep();
    let (level, line, info) = match res {
        Ok(x) => x,
        Err(Halt::Page(line)) => (Level::Page, line, Info::default()),
        Err(Halt::Stopped) => {
            if let Some(w) = r.work.take() {
                let _ = std::fs::remove_dir_all(w);
            }
            return None;
        }
    };
    let at = iso(now);
    let status = Status { at: at.clone(), level: level.as_str(), line: &line, info: &info };
    let _ = save_json(&dir.join("status.json"), &status);
    let _ = std::fs::write(dir.join("alarm"), format!("{}\n", level.as_str()));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("updater.log")) {
        let _ = writeln!(f, "{at} {} {line}", level.as_str());
    }
    prune(dir);
    Some(TickOut {
        level,
        status: serde_json::to_value(&status).unwrap_or(Value::Null),
        alert: level == Level::Page || prev != Some(level),
        line,
    })
}

// ---- the real steps and the real LEZ reader ----

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Whether `bin` may be run as a step: an absolute path to a regular executable file (links followed) that its
/// group and others cannot write.
pub fn check_binary(bin: &Path) -> Result<(), String> {
    if !bin.is_absolute() {
        return Err("is not an absolute path".into());
    }
    let m = std::fs::metadata(bin).map_err(|e| e.to_string())?;
    if !m.is_file() {
        return Err("is not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = m.permissions().mode();
        if mode & 0o111 == 0 {
            return Err(format!("is not executable (mode {:04o})", mode & 0o7777));
        }
        if mode & 0o022 != 0 {
            return Err(format!(
                "is writable by its group or others (mode {:04o}): chmod go-w {}",
                mode & 0o7777,
                bin.display()
            ));
        }
    }
    Ok(())
}

/// Steps as child processes: no shell, stdin closed, stdout and stderr appended to the log, in their own process
/// group (a stop or a timeout kills the whole group), polled every 50 ms.
pub struct ProcessSteps<'a> {
    pub stop: &'a AtomicBool,
}

const POLL: Duration = Duration::from_millis(50);
/// How much of a step's log is read back for its last line.
const TAIL_BYTES: u64 = 64 * 1024;

pub(crate) fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        if let Ok(pid) = i32::try_from(child.id()) {
            // SAFETY: kill(2) on the child's own process group (made with process_group(0)); no memory is touched.
            unsafe {
                kill(-pid, 9);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Steps for ProcessSteps<'_> {
    fn check(&self, bin: &Path) -> Result<(), String> {
        check_binary(bin)
    }

    fn run(&mut self, argv: &[String], log: &Path, timeout: Duration) -> Result<StepEnd, Fail> {
        let err = |e: std::io::Error| Fail::error("OSError", e.to_string());
        let f = std::fs::OpenOptions::new().append(true).open(log).map_err(err)?;
        let start = f.metadata().map_err(err)?.len();
        let f2 = f.try_clone().map_err(err)?;
        let mut cmd = std::process::Command::new(&argv[0]);
        cmd.args(&argv[1..]).stdin(std::process::Stdio::null()).stdout(f).stderr(f2);
        if let Some(d) = log.parent() {
            cmd.current_dir(d);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(err)?;
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {}
                Err(e) => {
                    kill_group(&mut child);
                    return Err(err(e));
                }
            }
            if self.stop.load(Ordering::SeqCst) {
                kill_group(&mut child);
                return Err(Fail::Stopped);
            }
            if Instant::now() >= deadline {
                kill_group(&mut child);
                return Ok(StepEnd::TimedOut);
            }
            std::thread::sleep(POLL);
        };
        let code = status.code().unwrap_or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                -status.signal().unwrap_or(0)
            }
            #[cfg(not(unix))]
            {
                -1
            }
        });
        let mut output = Vec::new();
        if let Ok(mut f) = std::fs::File::open(log) {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            let from = start.max(len.saturating_sub(TAIL_BYTES));
            if f.seek(SeekFrom::Start(from)).is_ok() {
                let _ = f.read_to_end(&mut output);
            }
        }
        Ok(StepEnd::Exited { code, output: String::from_utf8_lossy(&output).into_owned() })
    }
}

/// Standard base64 (with or without padding), as `getBlock` answers.
pub fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    let body = s.trim().trim_end_matches('=');
    for c in body.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("not base64 (byte {c:#04x})")),
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if bits >= 6 {
        return Err("not base64 (a dangling character)".into());
    }
    Ok(out)
}

/// LEZ blocks from a sequencer's JSON-RPC (`getBlock [id]`, base64), as `outbound_host`'s `Store` reads them: one
/// POST at a time, [`LEZ_PAUSE`] apart, the stop flag checked between reads and during each.
pub struct HttpLez<'a> {
    pub url: String,
    pub stop: &'a AtomicBool,
    last: Option<Instant>,
    pub reads: u64,
}

impl<'a> HttpLez<'a> {
    pub fn new(url: &str, stop: &'a AtomicBool) -> Self {
        HttpLez { url: url.to_string(), stop, last: None, reads: 0 }
    }
}

impl LezBlocks for HttpLez<'_> {
    fn get_block(&mut self, id: u64) -> Result<Vec<u8>, Fail> {
        if let Some(l) = self.last {
            while l.elapsed() < LEZ_PAUSE {
                if self.stop.load(Ordering::SeqCst) {
                    return Err(Fail::Stopped);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if self.stop.load(Ordering::SeqCst) {
            return Err(Fail::Stopped);
        }
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "getBlock", "params": [id]}).to_string();
        let r = http::post(&self.url, body.as_bytes(), self.stop, LEZ_TIMEOUT);
        self.last = Some(Instant::now());
        self.reads += 1;
        if self.stop.load(Ordering::SeqCst) {
            return Err(Fail::Stopped);
        }
        let b = r.map_err(|e| Fail::error("LezError", e))?;
        let v: Value =
            serde_json::from_slice(&b).map_err(|e| Fail::error("LezError", format!("getBlock: not JSON: {e}")))?;
        if let Some(e) = v.get("error") {
            return Err(Fail::error("LezError", format!("getBlock: {e}")));
        }
        let s = v
            .get("result")
            .and_then(Value::as_str)
            .ok_or_else(|| Fail::error("LezError", format!("getBlock {id}: no block")))?;
        base64_decode(s).map_err(|e| Fail::error("LezError", format!("getBlock {id}: {e}")))
    }
}
