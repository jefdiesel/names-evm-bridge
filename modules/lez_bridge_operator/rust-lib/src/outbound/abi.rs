//! The L1SigGate's ABI as `deploy/l1sig-watch.py` reads it: hex words, `pending()`, `committeeKeys()`, the
//! `submit(bytes,bytes,(uint256,bytes32)[])` run and its hash. Every decoder returns an error on short or
//! malformed data (the Python raises there too); none indexes past its input.

use super::Fail;

// Selectors and the event topic, from `cast sig` / `cast keccak` (vault/src/L1SigGate.sol): the same constants as
// deploy/l1sig-watch.py and deploy/l1sig-watchd.py.
pub const SEL_PENDING: &str = "e20ccec3"; // pending()
pub const SEL_CONTEST_WINDOW: &str = "3cb39682"; // CONTEST_WINDOW()
pub const SEL_KEYS: &str = "0b7b0291"; // committeeKeys()
pub const SEL_CHANNEL: &str = "b0c0c514"; // CHANNEL_ID()
pub const SEL_ERA: &str = "143e55e0"; // era(): the L1 fork digest the gate takes posts under
pub const SEL_SUBMIT: &str = "841ad310"; // submit(bytes,bytes,(uint256,bytes32)[])
pub const SEL_EJECTED: &str = "40b63b87"; // ejected(bytes32)
pub const SEL_ALARM_EPOCH: &str = "7555848a"; // alarmEpoch(bytes32)
pub const SEL_EPOCH: &str = "900cf0cf"; // epoch()
pub const SEL_DISPUTE: &str = "f240f7c3"; // dispute(): (uint64 at, uint64 blockId, bytes32 pendingHash, uint256 kind)
pub const SEL_TIP: &str = "b4c10d75"; // checkpointTipId()
pub const SEL_HALTED: &str = "b9b8af0b"; // halted()
/// UpdateAccepted(bytes32 journalDigest, bytes32 newState, uint64 blockId, bytes32 blockHash, uint64 signers,
/// uint256 finalizableAt)
pub const TOPIC_ACCEPTED: &str = "6ee5972afdd0fad1567e1b5625d1996b7272d869740f14a110280b8b32879a74";
/// A run entry's "counted" bit; the low 16 bits are the signer's key index.
pub const COUNTED: u64 = 1 << 16;

fn value_error(msg: String) -> Fail {
    Fail::error("ValueError", msg)
}

fn index_error(what: &str) -> Fail {
    Fail::error(
        "IndexError",
        format!("{what}: the ABI data is shorter than its offsets say"),
    )
}

/// Lower case, without `0x` (the Python's `bare`).
pub fn bare(h: &str) -> String {
    let h = h.trim().to_ascii_lowercase();
    match h.strip_prefix("0x") {
        Some(r) => r.to_string(),
        None => h,
    }
}

/// The first 16 hex digits, for the `0x{…[:16]}…` the messages print.
pub fn short(h: &str) -> String {
    bare(h).chars().take(16).collect()
}

pub fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn unhex(h: &str) -> Result<Vec<u8>, String> {
    let h = bare(h);
    if !h.len().is_multiple_of(2) || !is_hex(&h) {
        return Err(format!("not hex: {}", h.chars().take(40).collect::<String>()));
    }
    (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

pub fn unhex32(h: &str) -> Result<[u8; 32], String> {
    let v = unhex(h)?;
    v.as_slice()
        .try_into()
        .map_err(|_| format!("{} bytes where 32 were expected", v.len()))
}

pub fn hex(bytes: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(D[(b >> 4) as usize] as char);
        s.push(D[(b & 15) as usize] as char);
    }
    s
}

/// An RPC quantity or an ABI word as a number (the Python's `int(x, 16)`), refused above `u64::MAX`.
pub fn quantity(h: &str) -> Result<u64, Fail> {
    let d = bare(h);
    if d.is_empty() || !is_hex(&d) {
        return Err(value_error(format!("invalid literal for int() with base 16: '{h}'")));
    }
    let t = d.trim_start_matches('0');
    if t.len() > 16 {
        return Err(value_error(format!("0x{d} does not fit in 64 bits")));
    }
    if t.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(t, 16).map_err(|e| value_error(e.to_string()))
}

/// 32-byte words of ABI data (the Python's `words`).
pub fn words(hexdata: &str) -> Result<Vec<String>, Fail> {
    let d = bare(hexdata);
    if !d.len().is_multiple_of(64) {
        return Err(value_error(format!(
            "ABI data of {} bytes is not whole words",
            d.len() / 2
        )));
    }
    if !is_hex(&d) {
        return Err(value_error("ABI data is not hex".to_string()));
    }
    Ok((0..d.len()).step_by(64).map(|i| d[i..i + 64].to_string()).collect())
}

fn word_at<'a>(w: &'a [String], i: usize, what: &str) -> Result<&'a str, Fail> {
    w.get(i).map(String::as_str).ok_or_else(|| index_error(what))
}

fn offset(w: &[String], i: usize, what: &str) -> Result<usize, Fail> {
    let n = quantity(word_at(w, i, what)?)?;
    usize::try_from(n / 32).map_err(|_| index_error(what))
}

/// What `pending()` holds (vault/src/L1SigGate.sol), in the Python's field order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub journal_digest: String,
    pub prev_state: String,
    pub new_state: String,
    pub anchor_msg_id: String,
    pub block_hash: String,
    pub epoch: u64,
    pub block_id: u64,
    pub accepted_at: u64,
    pub signers: u64,
    pub run_hash: String,
    pub committee: String,
    pub start_parent: String,
    pub new_era: String,
    pub era_change: u64,
}

pub const PENDING_WORDS: usize = 14;

pub fn decode_pending(hexdata: &str) -> Result<Pending, Fail> {
    let w = words(hexdata)?;
    if w.len() != PENDING_WORDS {
        return Err(value_error(format!(
            "pending(): {} words, expected {PENDING_WORDS}",
            w.len()
        )));
    }
    Ok(Pending {
        journal_digest: w[0].clone(),
        prev_state: w[1].clone(),
        new_state: w[2].clone(),
        anchor_msg_id: w[3].clone(),
        block_hash: w[4].clone(),
        epoch: quantity(&w[5])?,
        block_id: quantity(&w[6])?,
        accepted_at: quantity(&w[7])?,
        signers: quantity(&w[8])?,
        run_hash: w[9].clone(),
        committee: w[10].clone(),
        start_parent: w[11].clone(),
        new_era: w[12].clone(),
        era_change: quantity(&w[13])?,
    })
}

/// A `bytes32[]` return value (the Python's `decode_bytes32_array`, which slices: a count past the end gives the
/// words that are there).
pub fn decode_bytes32_array(hexdata: &str) -> Result<Vec<String>, Fail> {
    let w = words(hexdata)?;
    let off = offset(&w, 0, "bytes32[]")?;
    let n = quantity(word_at(&w, off, "bytes32[]")?)? as usize;
    let lo = off.saturating_add(1).min(w.len());
    let hi = lo.saturating_add(n).min(w.len());
    Ok(w[lo..hi].to_vec())
}

/// One `(uint256 entry, bytes32 msgId)` of a submitted run. The entry is kept as its whole 32-byte word: the
/// gate's `runHashOf` hashes all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunEntry {
    pub word: String,
    pub msg: String,
}

impl RunEntry {
    /// The entry's low 64 bits (the counted bit and the key index live there).
    pub fn low(&self) -> u64 {
        u64::from_str_radix(&self.word[48..], 16).unwrap_or(0)
    }

    pub fn counted(&self) -> bool {
        self.low() & COUNTED != 0
    }

    pub fn index(&self) -> usize {
        (self.low() & 0xFFFF) as usize
    }
}

/// `submit(bytes journal, bytes seal, (uint256 entry, bytes32 msgId)[] run)` calldata -> the run.
pub fn decode_submit_run(calldata: &str) -> Result<Vec<RunEntry>, Fail> {
    let d = bare(calldata);
    let sel: String = d.chars().take(8).collect();
    if sel != SEL_SUBMIT {
        return Err(value_error(format!("not a submit call (selector 0x{sel})")));
    }
    let w = words(&d[8..])?;
    let off = offset(&w, 2, "submit run")?;
    let n = quantity(word_at(&w, off, "submit run")?)? as usize;
    let mut run = Vec::with_capacity(n.min(4096));
    for i in 0..n {
        let base = off + 1 + 2 * i;
        run.push(RunEntry {
            word: word_at(&w, base, "submit run")?.to_string(),
            msg: word_at(&w, base + 1, "submit run")?.to_string(),
        });
    }
    Ok(run)
}

/// L1SigGate.runHashOf: `sha256(tag || (entry, msgId) as 64 bytes each)`, hex.
pub fn run_hash(run: &[RunEntry]) -> Result<String, Fail> {
    let mut bytes = Vec::with_capacity(run.len() * 64);
    for e in run {
        bytes.extend(unhex32(&e.word).map_err(value_error)?);
        bytes.extend(unhex32(&e.msg).map_err(value_error)?);
    }
    Ok(hex(&l1sig_core::sha256(&[l1sig_core::RUN_TAG, &bytes])))
}

/// `dispute()`: `(uint64 at, uint64 blockId, bytes32 pendingHash, uint256 kind)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispute {
    pub at: u64,
    pub block_id: u64,
    pub pending_hash: String,
    pub kind: u64,
}

pub fn decode_dispute(hexdata: &str) -> Result<Dispute, Fail> {
    let w = words(hexdata)?;
    if w.len() < 4 {
        return Err(index_error("dispute()"));
    }
    Ok(Dispute {
        at: quantity(&w[0])?,
        block_id: quantity(&w[1])?,
        pending_hash: w[2].clone(),
        kind: quantity(&w[3])?,
    })
}

impl Dispute {
    /// The Python's `{4: "a fork alarm", 3: "a conflicting checkpoint"}.get(kind, f"kind {kind}")`.
    pub fn kind_name(&self) -> String {
        match self.kind {
            4 => "a fork alarm".to_string(),
            3 => "a conflicting checkpoint".to_string(),
            k => format!("kind {k}"),
        }
    }
}
