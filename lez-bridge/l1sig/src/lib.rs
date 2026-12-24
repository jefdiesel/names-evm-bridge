// SPDX-License-Identifier: MIT OR Apache-2.0
//! Accredited checkpoints (branch `seqsig-accredited`): option (b1) of
//! `proposal/SEQUENCER-SIGNATURES-STUDY.md`.
//!
//! An outbound update ending at LEZ block N counts when `T` distinct keys of the channel's ACCREDITED
//! committee on the Logos Blockchain (L1) signed channel-inscription transactions that carry block N or
//! build on it, and that committee is followed through the channel's configuration history, each new
//! set signed by the configuration threshold of the previous one. This crate checks all of it natively,
//! from the bytes the L1 transactions are signed over. It has no risc0 and no LEZ dependency, so it
//! builds anywhere; the guests run the same functions.
//!
//! # Formats (READ from logos-blockchain at tags 0.3.4 and 0.3.5-rc.1 = `f6d4267f`, the rev LEZ
//! v0.4.0-rc3 pins)
//!
//! - **Transaction bytes** (what the hash and so the signatures cover): `[fork digest (32 bytes) ||]
//!   u8(op count) || (opcode || op payload)...`. Node 0.3.4 (the public Logos testnet today) has no fork
//!   digest; from 0.3.5 the transaction starts with the 32-byte fork digest, which changes at every era
//!   boundary. [`Era`] names which one a proof accepts; it is pinned, never inferred.
//! - **Transaction hash**: `Blake2b-256("MANTLE_TXHASH_V1" || transaction bytes)`.
//! - **ChannelInscribe** (opcode `0x11`) payload: `channel[32] || u32le(len) || inscription || parent[32]
//!   || signer[32]`; its message id `MsgId = Blake2b-256(payload)`; it is signed (Ed25519,
//!   `verify_strict`) by `signer` over the transaction hash. The LEZ sequencer puts it FIRST in its
//!   transaction (LEZ rc3 `lez/sequencer/actors/bedrock/src/actor.rs:374-394`); this crate requires
//!   that and reads no other op (they are hashed as they are).
//! - **ChannelConfig** (opcode `0x10`) payload: `channel[32] || parent[32] || u16le(n) || keys[32]*n ||
//!   u32le(posting_timeframe) || u32le(posting_timeout) || u16le(configuration_threshold) ||
//!   u16le(transfer_threshold)`; its id (the channel's new config tip) is `Blake2b-256(payload)`. L1
//!   accepts it when `parent` is the channel's config tip and it carries EXACTLY
//!   `configuration_threshold` signatures over the transaction hash, by distinct indexes into the
//!   current accredited keys, ascending (node `core/src/mantle/ops/channel/config.rs`,
//!   `core/src/proofs/channel_multi_sig_proof.rs`).
//! - **The inscribed LEZ block**: `borsh(Block)` = `block_id u64le || prev_block_hash || hash ||
//!   timestamp u64le || body || bedrock_status u8`; `hash = SHA-256("/LEE/v0.3/Message/Block/" || 0^8 ||
//!   bytes[0..40] || bytes[72..len-1])` (LEZ rc3 `lez/common/src/block.rs:51-57`, `:86-91`,
//!   `:131-140`). Only the header is read; the body is hashed, never parsed.
//!
//! # What [`check_endorsement`] accepts
//!
//! A contiguous run of posts on the committee's channel that STARTS AT THE GATE'S LAST CHECKPOINT: the
//! first post names `start.parent` (the MsgId of the post that carried the last applied update's end
//! block) and the fold starts at `start.tip` (that block); every later post names the previous post's
//! MsgId (one L1 channel lineage). Walking it as an honest sequencer folds the channel (LEZ rc3
//! `lez/chain_state/src/chain.rs:57-62`: "applies every entry whose block extends the tip so far and
//! skips the rest"), a post EXTENDS when its block's hash recomputes, its id is the tip's + 1 and its
//! `prev_block_hash` is the tip's hash. The fold must reach N (the anchor). Posts that carry a signature
//! are the endorsements: each must be at or after N's post, signed by a committee key over its
//! transaction hash, and must extend; each key counts once. At least the committee's threshold of
//! distinct keys must have signed, and the last post must be one of them. The whole run is committed by
//! its hash ([`run_hash`]) so the gate can bind the run the submitter publishes. An era boundary may sit
//! inside the run (`next_era`, [`Post::switch`]).
//!
//! What an endorsement means comes from the honest sequencer, not from this check: an honest key's next
//! block has `prev_block_hash` equal to a block it executed (study §4.3). A dishonest key can sign
//! anything; the vault's assumption is that fewer than `T` keys of the committee collude.
//!
//! Not checked: L1 inclusion or finality of any post (no light client exists; the gate's contest
//! window covers it), the round-robin slot rule, the fee op, the LEZ block body.

use borsh::{BorshDeserialize, BorshSerialize};
use curve25519_dalek::edwards::CompressedEdwardsY;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest as _, Sha256};

type Blake2b256 = blake2::Blake2b<blake2::digest::consts::U32>;

pub const TXHASH_TAG: &[u8] = b"MANTLE_TXHASH_V1";
pub const OP_CONFIG: u8 = 0x10;
pub const OP_INSCRIBE: u8 = 0x11;
/// The LEZ block hash's prefix: the tag and 8 zero bytes (LEZ rc3 `lez/common/src/block.rs`).
pub const LEZ_BLOCK_TAG: &[u8] = b"/LEE/v0.3/Message/Block/\0\0\0\0\0\0\0\0";
/// The shortest borsh LEZ block: an 80-byte header and the status byte.
pub const LEZ_MIN_BLOCK: usize = 81;
pub const COMMITTEE_TAG: &[u8] = b"RFP022/l1sig/committee/v1";
/// Largest committee accepted (bitmaps are u64; the gate has the same limit).
pub const MAX_KEYS: usize = 64;
/// Bytes [`update_tail`] appends to the vault journal.
pub const TAIL_LEN: usize = 608;
pub const KIND_ROTATION: u8 = 1;
pub const KIND_EQUIVOCATION: u8 = 2;
pub const KIND_CHECKPOINT: u8 = 3;
pub const KIND_POST: u8 = 4;

/// Which signed format a proof accepts. Pinned by the gate (its `ERA`), never taken from the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Era {
    /// Node 0.3.4 (the public Logos testnet as of 2026-11-18): no fork digest.
    V034,
    /// Node 0.3.5 and later: the transaction starts with this fork digest.
    Forked([u8; 32]),
}

impl Era {
    /// The gate's 32-byte word for this era: the fork digest, or zero for the 0.3.4 format.
    #[must_use]
    pub fn word(&self) -> [u8; 32] {
        match self {
            Self::V034 => [0; 32],
            Self::Forked(d) => *d,
        }
    }

    fn strip<'a>(&self, tx: &'a [u8]) -> Result<&'a [u8], Error> {
        match self {
            Self::V034 => Ok(tx),
            Self::Forked(d) => {
                if tx.len() < 32 || tx[..32] != d[..] {
                    return Err(Error::WrongEra);
                }
                Ok(&tx[32..])
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    WrongEra,
    /// The transaction's first op is not the expected one (or the transaction has no op).
    FirstOp { want: u8, got: Option<u8> },
    Truncated,
    BadCommittee(&'static str),
    WrongChannel { post: usize },
    BrokenChain { post: usize },
    AnchorMismatch,
    NotABlock { post: usize },
    NotInCommittee { post: usize },
    BadSignature { post: usize },
    /// A signed post whose block does not extend the LEZ chain from N.
    NotExtending { post: usize },
    DuplicateSigner { post: usize },
    UnsignedLast,
    /// A counted post before the post that carries N.
    BeforeAnchor { post: usize },
    /// A `switch` with no `next_era`, a second switch, or `next_era` equal to `era`.
    BadEraSwitch,
    NoPosts,
    BelowThreshold { signers: u32, threshold: u16 },
    WrongConfigParent,
    /// L1 takes exactly `configuration_threshold` signatures on a config op.
    SignatureCount { got: usize, want: u16 },
    IndexOrder,
    BadIndex(u16),
    NewCommittee(&'static str),
    NotSameSigner,
    NotSameParent,
    NotSameChannel,
    SameMessage,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[must_use]
pub fn blake2b256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Blake2b256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

#[must_use]
pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// `Blake2b-256("MANTLE_TXHASH_V1" || tx)`, over the bytes exactly as given (with the fork digest, if
/// the era has one).
#[must_use]
pub fn tx_hash(tx: &[u8]) -> [u8; 32] {
    blake2b256(&[TXHASH_TAG, tx])
}

/// A canonical encoding of a point that is not of small order (the same rule as `seqsig_core::key_ok`).
#[must_use]
pub fn key_ok(key: &[u8; 32]) -> bool {
    match CompressedEdwardsY(*key).decompress() {
        Some(p) => p.compress().to_bytes() == *key && !p.is_small_order(),
        None => false,
    }
}

/// Ed25519 `verify_strict` of `sig` by `key` over `msg` (what the node uses, kms `public.rs:64`).
#[must_use]
pub fn verify(key: &[u8; 32], msg: &[u8; 32], sig: &[u8; 64]) -> bool {
    match VerifyingKey::from_bytes(key) {
        Ok(k) => k.verify_strict(msg, &Signature::from_bytes(sig)).is_ok(),
        Err(_) => false,
    }
}

fn arr32(b: &[u8]) -> [u8; 32] {
    let mut a = [0u8; 32];
    a.copy_from_slice(b);
    a
}

/// The first op of a transaction: its opcode and every byte after it (this op's payload and any later
/// ops).
fn first_op<'a>(era: &Era, tx: &'a [u8], want: u8) -> Result<&'a [u8], Error> {
    let rest = era.strip(tx)?;
    match rest {
        [count, op, body @ ..] if *count >= 1 && *op == want => Ok(body),
        [count, op, ..] if *count >= 1 => Err(Error::FirstOp { want, got: Some(*op) }),
        _ => Err(Error::FirstOp { want, got: None }),
    }
}

/// A ChannelInscribe read from a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inscription<'a> {
    pub tx_hash: [u8; 32],
    pub channel: [u8; 32],
    pub payload: &'a [u8],
    pub parent: [u8; 32],
    pub signer: [u8; 32],
    pub msg_id: [u8; 32],
}

/// Reads the ChannelInscribe that must be the first op of `tx` (in `era`'s format) and hashes the
/// transaction. Checks no signature.
pub fn parse_post<'a>(era: &Era, tx: &'a [u8]) -> Result<Inscription<'a>, Error> {
    read_post(era, tx, true)
}

/// [`parse_post`]; `with_hash = false` leaves `tx_hash` zero. A guest pays for Blake2b per byte (no
/// accelerator), so a post that carries no signature is hashed once (its MsgId), not twice.
fn read_post<'a>(era: &Era, tx: &'a [u8], with_hash: bool) -> Result<Inscription<'a>, Error> {
    let body = first_op(era, tx, OP_INSCRIBE)?;
    if body.len() < 36 {
        return Err(Error::Truncated);
    }
    let n = u32::from_le_bytes([body[32], body[33], body[34], body[35]]) as usize;
    let end = 36usize.checked_add(n).and_then(|x| x.checked_add(64)).ok_or(Error::Truncated)?;
    if body.len() < end {
        return Err(Error::Truncated);
    }
    let op = &body[..end];
    Ok(Inscription {
        tx_hash: if with_hash { tx_hash(tx) } else { [0; 32] },
        channel: arr32(&op[..32]),
        payload: &op[36..36 + n],
        parent: arr32(&op[36 + n..68 + n]),
        signer: arr32(&op[68 + n..100 + n]),
        msg_id: blake2b256(&[op]),
    })
}

/// A ChannelConfig read from a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigOp {
    pub tx_hash: [u8; 32],
    pub channel: [u8; 32],
    pub parent: [u8; 32],
    pub keys: Vec<[u8; 32]>,
    pub posting_timeframe: u32,
    pub posting_timeout: u32,
    pub configuration_threshold: u16,
    pub transfer_threshold: u16,
    /// `Blake2b-256(payload)`: the channel's config tip once L1 applies it.
    pub id: [u8; 32],
}

/// Reads the ChannelConfig that must be the first op of `tx` (in `era`'s format). Checks no signature.
pub fn parse_config(era: &Era, tx: &[u8]) -> Result<ConfigOp, Error> {
    let body = first_op(era, tx, OP_CONFIG)?;
    if body.len() < 66 {
        return Err(Error::Truncated);
    }
    let n = u16::from_le_bytes([body[64], body[65]]) as usize;
    let end = 66 + 32 * n + 12;
    if body.len() < end {
        return Err(Error::Truncated);
    }
    let op = &body[..end];
    let t = &op[66 + 32 * n..];
    Ok(ConfigOp {
        tx_hash: tx_hash(tx),
        channel: arr32(&op[..32]),
        parent: arr32(&op[32..64]),
        keys: (0..n).map(|i| arr32(&op[66 + 32 * i..98 + 32 * i])).collect(),
        posting_timeframe: u32::from_le_bytes([t[0], t[1], t[2], t[3]]),
        posting_timeout: u32::from_le_bytes([t[4], t[5], t[6], t[7]]),
        configuration_threshold: u16::from_le_bytes([t[8], t[9]]),
        transfer_threshold: u16::from_le_bytes([t[10], t[11]]),
        id: blake2b256(&[op]),
    })
}

/// The header of an inscribed LEZ block, and whether its hash recomputes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LezHeader {
    pub block_id: u64,
    pub prev: [u8; 32],
    pub hash: [u8; 32],
    pub timestamp: u64,
    pub hash_ok: bool,
}

/// Reads a borsh LEZ block's header and recomputes its hash; `None` if it is too short to be one.
#[must_use]
pub fn lez_header(payload: &[u8]) -> Option<LezHeader> {
    if payload.len() < LEZ_MIN_BLOCK {
        return None;
    }
    let block_id = u64::from_le_bytes(payload[..8].try_into().ok()?);
    let timestamp = u64::from_le_bytes(payload[72..80].try_into().ok()?);
    let hash = arr32(&payload[40..72]);
    let got = sha256(&[LEZ_BLOCK_TAG, &payload[..40], &payload[72..payload.len() - 1]]);
    Some(LezHeader { block_id, prev: arr32(&payload[8..40]), hash, timestamp, hash_ok: got == hash })
}

/// A channel's accredited committee as the gate follows it: the keys in L1 order (config-op signatures
/// name keys by index, and the round robin goes in that order, so the order is kept), the
/// configuration threshold, and the config tip that set it (zero for a channel created by its first
/// inscription, or when the deployer's genesis did not record it).
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Committee {
    pub channel: [u8; 32],
    pub config_id: [u8; 32],
    pub threshold: u16,
    pub keys: Vec<[u8; 32]>,
}

impl Committee {
    /// 1 <= n <= 64; every key canonical, of large order and DISTINCT by bytes (stricter than L1, which
    /// does not check distinctness: a committee listing one key twice is refused, so one holder never
    /// gets two votes here); 1 <= threshold <= n.
    pub fn check(&self) -> Result<(), Error> {
        let n = self.keys.len();
        if n == 0 || n > MAX_KEYS {
            return Err(Error::BadCommittee("size"));
        }
        if self.threshold == 0 || usize::from(self.threshold) > n {
            return Err(Error::BadCommittee("threshold"));
        }
        for (i, k) in self.keys.iter().enumerate() {
            if !key_ok(k) {
                return Err(Error::BadCommittee("key"));
            }
            if self.keys[..i].contains(k) {
                return Err(Error::BadCommittee("duplicate key"));
            }
        }
        Ok(())
    }

    /// `SHA-256("RFP022/l1sig/committee/v1" || channel || config_id || u16be(threshold) || u16be(n) ||
    /// keys)`: the gate computes the same from a rotation's journal.
    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(COMMITTEE_TAG);
        h.update(self.channel);
        h.update(self.config_id);
        h.update(self.threshold.to_be_bytes());
        h.update((self.keys.len() as u16).to_be_bytes());
        for k in &self.keys {
            h.update(k);
        }
        h.finalize().into()
    }

    #[must_use]
    pub fn index_of(&self, key: &[u8; 32]) -> Option<usize> {
        self.keys.iter().position(|k| k == key)
    }
}

/// One post of a run: the transaction bytes, the signature of the inscription's signer when this
/// post is counted as an endorsement, and `switch` on the first post in the witness's `next_era`
/// format (an era boundary inside the run; the MsgId does not depend on the era, so the chain links
/// across it).
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Post {
    pub tx: Vec<u8>,
    pub sig: Option<[u8; 64]>,
    pub switch: bool,
}

/// Where a run starts: the gate's last checkpoint. `parent` is the MsgId of the post that carried the
/// last applied update's end block (the first post of the run must name it), `tip` that block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Start {
    pub parent: [u8; 32],
    pub tip: Anchor,
}

#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct EndorseWitness {
    pub committee: Committee,
    pub era: Era,
    /// The format of the posts from the first `switch` on (an era boundary), if any.
    pub next_era: Option<Era>,
    pub start: Start,
    pub posts: Vec<Post>,
}

/// The LEZ block an update ends at (the TrustedTip run's tip).
#[derive(Clone, Copy, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Anchor {
    pub block_id: u64,
    pub block_hash: [u8; 32],
}

/// A run entry's word: the post's signer as a committee index (`NOT_A_MEMBER` when it is not one) and,
/// in bit 16, whether this post is a counted endorsement (its signature was checked).
pub const NOT_A_MEMBER: u16 = 0xffff;
pub const RUN_TAG: &[u8] = b"RFP022/l1sig/run/v1";

/// What [`check_endorsement`] accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endorsement {
    pub committee_hash: [u8; 32],
    pub threshold: u16,
    pub n: u16,
    /// Bit i: committee key i endorsed.
    pub signer_bitmap: u64,
    /// (key index, MsgId of the post counted for it), ascending by index.
    pub counted: Vec<(u16, [u8; 32])>,
    /// Every post of the run in order: (signer index or NOT_A_MEMBER, counted, MsgId).
    pub run: Vec<(u16, bool, [u8; 32])>,
    pub channel: [u8; 32],
    pub era: [u8; 32],
    /// The era of the last post (= `era` unless the run crosses an era boundary).
    pub last_era: [u8; 32],
    /// Bit i: key i endorsed with a post in `last_era`.
    pub last_era_bitmap: u64,
    pub start: Start,
    pub anchor: Anchor,
    pub anchor_msg: [u8; 32],
    pub last_msg: [u8; 32],
    /// LEZ timestamps (ms): of block N, and the smallest among the counted posts' blocks.
    pub anchor_ts: u64,
    pub min_counted_ts: u64,
    /// LEZ blocks the fold extended (N included) and posts it skipped.
    pub extended: u32,
    pub skipped: u32,
}

impl Endorsement {
    #[must_use]
    pub fn signers(&self) -> u32 {
        self.signer_bitmap.count_ones()
    }

    /// `SHA-256("RFP022/l1sig/run/v1" || (u256be(signer | counted << 16) || msg_id)...)` over the run.
    #[must_use]
    pub fn run_hash(&self) -> [u8; 32] {
        run_hash(&self.run)
    }
}

#[must_use]
pub fn run_entry(signer: u16, counted: bool) -> u64 {
    u64::from(signer) | (u64::from(counted) << 16)
}

#[must_use]
pub fn run_hash(run: &[(u16, bool, [u8; 32])]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(RUN_TAG);
    for (s, c, m) in run {
        h.update(word_u64(run_entry(*s, *c)));
        h.update(m);
    }
    h.finalize().into()
}

/// Accepts a run of posts that starts at the gate's last checkpoint (`w.start`: the first post's
/// parent is `start.parent`, and the fold starts at `start.tip`), reaches `anchor` (LEZ block N) and,
/// on posts at or after N's, carries endorsements by at least the committee's threshold of distinct
/// committee keys (see the crate docs). Any malformed or unverifiable part refuses the whole witness.
pub fn check_endorsement(w: &EndorseWitness, anchor: &Anchor) -> Result<Endorsement, Error> {
    let c = &w.committee;
    c.check()?;
    let last = w.posts.last().ok_or(Error::NoPosts)?;
    if last.sig.is_none() {
        return Err(Error::UnsignedLast);
    }
    if w.next_era == Some(w.era) {
        return Err(Error::BadEraSwitch);
    }
    let mut era = w.era;
    let mut switched = false;
    let mut prev_msg = w.start.parent;
    let mut tip = (w.start.tip.block_id, w.start.tip.block_hash);
    let mut reached: Option<([u8; 32], u64)> = None; // (N's MsgId, N's timestamp) once the fold reaches N
    let (mut bitmap, mut last_era_bitmap) = (0u64, 0u64);
    let mut counted: Vec<(u16, [u8; 32])> = Vec::new();
    let mut run: Vec<(u16, bool, [u8; 32])> = Vec::with_capacity(w.posts.len());
    let (mut extended, mut skipped) = (0u32, 0u32);
    let mut min_ts = u64::MAX;
    for (i, post) in w.posts.iter().enumerate() {
        if post.switch {
            match (switched, w.next_era) {
                (false, Some(ne)) => {
                    switched = true;
                    era = ne;
                }
                _ => return Err(Error::BadEraSwitch),
            }
        }
        let ins = read_post(&era, &post.tx, post.sig.is_some())?;
        if ins.channel != c.channel {
            return Err(Error::WrongChannel { post: i });
        }
        if ins.parent != prev_msg {
            return Err(Error::BrokenChain { post: i });
        }
        let header = lez_header(ins.payload);
        let extends = match header {
            Some(h) if h.hash_ok && Some(h.block_id) == tip.0.checked_add(1) && h.prev == tip.1 => {
                tip = (h.block_id, h.hash);
                if reached.is_none() && tip == (anchor.block_id, anchor.block_hash) {
                    reached = Some((ins.msg_id, h.timestamp));
                }
                true
            }
            _ => false,
        };
        if extends {
            extended += 1;
        } else {
            skipped += 1;
        }
        let member = c.index_of(&ins.signer);
        if let Some(sig) = &post.sig {
            let idx = member.ok_or(Error::NotInCommittee { post: i })?;
            if !verify(&ins.signer, &ins.tx_hash, sig) {
                return Err(Error::BadSignature { post: i });
            }
            if !extends {
                return Err(Error::NotExtending { post: i });
            }
            if reached.is_none() {
                return Err(Error::BeforeAnchor { post: i });
            }
            if bitmap & (1u64 << idx) != 0 {
                return Err(Error::DuplicateSigner { post: i });
            }
            bitmap |= 1u64 << idx;
            if switched {
                last_era_bitmap |= 1u64 << idx;
            }
            counted.push((idx as u16, ins.msg_id));
            if let Some(h) = header {
                min_ts = min_ts.min(h.timestamp);
            }
        }
        run.push((member.map_or(NOT_A_MEMBER, |m| m as u16), post.sig.is_some(), ins.msg_id));
        prev_msg = ins.msg_id;
    }
    let (anchor_msg, anchor_ts) = reached.ok_or(Error::AnchorMismatch)?;
    let signers = bitmap.count_ones();
    if signers < u32::from(c.threshold) {
        return Err(Error::BelowThreshold { signers, threshold: c.threshold });
    }
    counted.sort_unstable_by_key(|x| x.0);
    Ok(Endorsement {
        committee_hash: c.hash(),
        threshold: c.threshold,
        n: c.keys.len() as u16,
        signer_bitmap: bitmap,
        counted,
        run,
        channel: c.channel,
        era: w.era.word(),
        last_era: era.word(),
        last_era_bitmap: if switched { last_era_bitmap } else { bitmap },
        start: w.start,
        anchor: *anchor,
        anchor_msg,
        last_msg: prev_msg,
        anchor_ts,
        min_counted_ts: min_ts,
        extended,
        skipped,
    })
}

/// One signature of a config op: the index of the current committee key that made it.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct IndexedSig {
    pub index: u16,
    pub sig: [u8; 64],
}

#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct RotationWitness {
    pub committee: Committee,
    pub era: Era,
    pub tx: Vec<u8>,
    pub sigs: Vec<IndexedSig>,
}

/// What [`check_rotation`] accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rotation {
    pub old_hash: [u8; 32],
    pub new: Committee,
    pub new_hash: [u8; 32],
    /// Bit i: old committee key i signed the config op.
    pub signer_bitmap: u64,
    pub era: [u8; 32],
}

/// A ChannelConfig op that L1 would accept on top of `w.committee`: same channel, `parent` = the
/// committee's config tip, exactly `threshold` signatures by distinct indexes in ascending order, each
/// `verify_strict` over the transaction hash. The new committee (keys in the op's order, its
/// configuration threshold, config tip = the op's id) must pass [`Committee::check`].
pub fn check_rotation(w: &RotationWitness) -> Result<Rotation, Error> {
    let c = &w.committee;
    c.check()?;
    let op = parse_config(&w.era, &w.tx)?;
    if op.channel != c.channel {
        return Err(Error::WrongChannel { post: 0 });
    }
    if op.parent != c.config_id {
        return Err(Error::WrongConfigParent);
    }
    if w.sigs.len() != usize::from(c.threshold) {
        return Err(Error::SignatureCount { got: w.sigs.len(), want: c.threshold });
    }
    let mut bitmap = 0u64;
    let mut last: Option<u16> = None;
    for s in &w.sigs {
        if last.is_some_and(|l| s.index <= l) {
            return Err(Error::IndexOrder);
        }
        last = Some(s.index);
        let key = c.keys.get(usize::from(s.index)).ok_or(Error::BadIndex(s.index))?;
        if !verify(key, &op.tx_hash, &s.sig) {
            return Err(Error::BadSignature { post: usize::from(s.index) });
        }
        bitmap |= 1u64 << s.index;
    }
    let new = Committee { channel: c.channel, config_id: op.id, threshold: op.configuration_threshold, keys: op.keys };
    new.check().map_err(|e| match e {
        Error::BadCommittee(why) => Error::NewCommittee(why),
        other => other,
    })?;
    Ok(Rotation { old_hash: c.hash(), new_hash: new.hash(), new, signer_bitmap: bitmap, era: w.era.word() })
}

/// One signed transaction, in its own era's format (evidence may span an era boundary).
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SignedTx {
    pub era: Era,
    pub tx: Vec<u8>,
    pub sig: [u8; 64],
}

#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct EquivocationWitness {
    pub a: SignedTx,
    pub b: SignedTx,
}

/// One key signed two different posts at one parent of one channel. L1 can include at most one of
/// them on a branch; the other was signed anyway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Equivocation {
    pub channel: [u8; 32],
    pub key: [u8; 32],
    pub parent: [u8; 32],
    /// The two MsgIds, smaller first.
    pub msg_lo: [u8; 32],
    pub msg_hi: [u8; 32],
}

/// Two posts, each signed (`verify_strict` over its own transaction hash) by its inscription's signer:
/// same channel, same signer, same parent, different MsgIds. The same post re-sent in another
/// transaction (another fee op, another era's digest) has the same MsgId and is not an equivocation.
pub fn check_equivocation(w: &EquivocationWitness) -> Result<Equivocation, Error> {
    let a = parse_post(&w.a.era, &w.a.tx)?;
    let b = parse_post(&w.b.era, &w.b.tx)?;
    if !verify(&a.signer, &a.tx_hash, &w.a.sig) {
        return Err(Error::BadSignature { post: 0 });
    }
    if !verify(&b.signer, &b.tx_hash, &w.b.sig) {
        return Err(Error::BadSignature { post: 1 });
    }
    if a.channel != b.channel {
        return Err(Error::NotSameChannel);
    }
    if a.signer != b.signer {
        return Err(Error::NotSameSigner);
    }
    if a.parent != b.parent {
        return Err(Error::NotSameParent);
    }
    if a.msg_id == b.msg_id {
        return Err(Error::SameMessage);
    }
    let (msg_lo, msg_hi) = if a.msg_id < b.msg_id { (a.msg_id, b.msg_id) } else { (b.msg_id, a.msg_id) };
    Ok(Equivocation { channel: a.channel, key: a.signer, parent: a.parent, msg_lo, msg_hi })
}

// ---------------------------------------------------------------------- journals (Solidity ABI)

fn word_u64(v: u64) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[24..].copy_from_slice(&v.to_be_bytes());
    w
}

fn endorsement_words(e: &Endorsement) -> [[u8; 32]; 19] {
    [
        e.committee_hash,
        word_u64(u64::from(e.threshold)),
        word_u64(u64::from(e.n)),
        word_u64(e.signer_bitmap),
        e.run_hash(),
        e.channel,
        e.era,
        word_u64(e.anchor.block_id),
        e.anchor.block_hash,
        e.anchor_msg,
        e.last_msg,
        e.start.parent,
        word_u64(e.start.tip.block_id),
        e.start.tip.block_hash,
        e.last_era,
        word_u64(e.last_era_bitmap),
        word_u64(e.anchor_ts),
        word_u64(e.min_counted_ts),
        word_u64(e.run.len() as u64),
    ]
}

/// The 608 bytes the update guest appends to `abi.encode(UpdateJournal)`: `abi.encode(bytes32
/// committeeHash, uint256 threshold, uint256 committeeSize, uint256 signerBitmap, bytes32 runHash, bytes32
/// channel, bytes32 era, uint256 blockId, bytes32 blockHash, bytes32 anchorMsgId, bytes32 lastMsgId,
/// bytes32 startParent, uint256 startTipId, bytes32 startTipHash, bytes32 lastEra, uint256
/// lastEraSigners, uint256 anchorTimestamp, uint256 minCountedTimestamp, uint256 runLength)`.
#[must_use]
pub fn update_tail(e: &Endorsement) -> [u8; TAIL_LEN] {
    let mut t = [0u8; TAIL_LEN];
    for (i, w) in endorsement_words(e).iter().enumerate() {
        t[32 * i..32 * i + 32].copy_from_slice(w);
    }
    t
}

/// Aux journal, kind 3: `abi.encode(uint256 3, <the 19 words of update_tail>)` (640 bytes): a quorum's
/// endorsement of (N, hash) on its own: the gate's evidence of a conflicting quorum, and (when its
/// counted posts are deep enough in LEZ time) the resolution of a dispute.
#[must_use]
pub fn checkpoint_journal(e: &Endorsement) -> Vec<u8> {
    let mut j = word_u64(u64::from(KIND_CHECKPOINT)).to_vec();
    j.extend_from_slice(&update_tail(e));
    j
}

/// Aux journal, kind 4: `abi.encode(uint256 4, bytes32 channel, bytes32 key, bytes32 parent, bytes32
/// msgId)` (160 bytes): one post, signed by its signer (`verify_strict` over its transaction hash).
/// The gate's fork alarm: a committee key's post at a parent inside a pending run, other than the
/// run's own post there.
#[must_use]
pub fn post_journal(ins: &Inscription<'_>) -> Vec<u8> {
    let mut j = word_u64(u64::from(KIND_POST)).to_vec();
    for w in [ins.channel, ins.signer, ins.parent, ins.msg_id] {
        j.extend_from_slice(&w);
    }
    j
}

/// One signed post, checked: what kind 4 proves.
pub fn check_post(w: &SignedTx) -> Result<Inscription<'_>, Error> {
    let ins = parse_post(&w.era, &w.tx)?;
    if !verify(&ins.signer, &ins.tx_hash, &w.sig) {
        return Err(Error::BadSignature { post: 0 });
    }
    Ok(ins)
}

/// Aux journal, kind 2: `abi.encode(uint256 2, bytes32 channel, bytes32 key, bytes32 parent, bytes32
/// msgLo, bytes32 msgHi)` (192 bytes).
#[must_use]
pub fn equivocation_journal(q: &Equivocation) -> Vec<u8> {
    let mut j = word_u64(u64::from(KIND_EQUIVOCATION)).to_vec();
    for w in [q.channel, q.key, q.parent, q.msg_lo, q.msg_hi] {
        j.extend_from_slice(&w);
    }
    j
}

/// Aux journal, kind 1: `abi.encode(uint256 1, bytes32 channel, bytes32 era, bytes32 oldCommittee,
/// bytes32 newCommittee, bytes32 parentConfig, bytes32 newConfig, uint256 signerBitmap, uint256
/// newThreshold, bytes32[] newKeys)`. The gate recomputes `newCommittee` from the last four.
#[must_use]
pub fn rotation_journal(r: &Rotation, old_config: &[u8; 32]) -> Vec<u8> {
    let mut j = Vec::with_capacity(32 * (11 + r.new.keys.len()));
    for w in [
        word_u64(u64::from(KIND_ROTATION)),
        r.new.channel,
        r.era,
        r.old_hash,
        r.new_hash,
        *old_config,
        r.new.config_id,
        word_u64(r.signer_bitmap),
        word_u64(u64::from(r.new.threshold)),
        word_u64(32 * 10), // offset of the dynamic array: right after the 10 head words
        word_u64(r.new.keys.len() as u64),
    ] {
        j.extend_from_slice(&w);
    }
    for k in &r.new.keys {
        j.extend_from_slice(k);
    }
    j
}

/// What the aux guest takes: one of the three statements.
#[derive(Clone, Debug, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum AuxInput {
    Rotation(RotationWitness),
    Equivocation(EquivocationWitness),
    Checkpoint { witness: EndorseWitness, anchor: Anchor },
    Post(SignedTx),
}

/// The aux guest's whole logic: check the statement, return its journal.
pub fn aux_journal(input: &AuxInput) -> Result<Vec<u8>, Error> {
    match input {
        AuxInput::Rotation(w) => check_rotation(w).map(|r| rotation_journal(&r, &w.committee.config_id)),
        AuxInput::Equivocation(w) => check_equivocation(w).map(|q| equivocation_journal(&q)),
        AuxInput::Checkpoint { witness, anchor } => check_endorsement(witness, anchor).map(|e| checkpoint_journal(&e)),
        AuxInput::Post(w) => check_post(w).map(|i| post_journal(&i)),
    }
}

/// The witness JSON `tools/l1sig-fetch.py` writes (feature `cli`): see `src/bin/l1sig-witness.rs`.
#[cfg(feature = "cli")]
pub mod json {
    use super::*;
    use serde_json::Value;

    /// A parsed witness: the update guest's second input (its anchor is only for a native check), or an
    /// aux guest input.
    pub enum Parsed {
        Update(EndorseWitness, Anchor),
        Aux(AuxInput),
    }

    type R<T> = Result<T, String>;

    fn hex(v: &Value, what: &str) -> R<Vec<u8>> {
        let s = v.as_str().ok_or(format!("{what}: not a hex string"))?;
        let s = s.strip_prefix("0x").unwrap_or(s);
        if s.len() % 2 != 0 {
            return Err(format!("{what}: odd hex"));
        }
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| format!("{what}: hex"))).collect()
    }

    fn h32(v: &Value, what: &str) -> R<[u8; 32]> {
        hex(v, what)?.try_into().map_err(|_| format!("{what}: not 32 bytes"))
    }

    fn h64(v: &Value, what: &str) -> R<[u8; 64]> {
        hex(v, what)?.try_into().map_err(|_| format!("{what}: not 64 bytes"))
    }

    fn num(v: &Value, what: &str) -> R<u64> {
        v.as_u64().ok_or(format!("{what}: not a number"))
    }

    fn era(v: &Value) -> R<Era> {
        if v.is_null() { Ok(Era::V034) } else { Ok(Era::Forked(h32(v, "era")?)) }
    }

    fn committee(v: &Value) -> R<Committee> {
        Ok(Committee {
            channel: h32(&v["channel"], "committee.channel")?,
            config_id: if v["config_id"].is_null() { [0; 32] } else { h32(&v["config_id"], "committee.config_id")? },
            threshold: u16::try_from(num(&v["threshold"], "committee.threshold")?).map_err(|_| "threshold".to_string())?,
            keys: v["keys"].as_array().ok_or("committee.keys")?.iter().map(|k| h32(k, "key")).collect::<R<_>>()?,
        })
    }

    fn endorse(v: &Value) -> R<(EndorseWitness, Anchor)> {
        let posts = v["posts"]
            .as_array()
            .ok_or("posts")?
            .iter()
            .map(|p| {
                Ok(Post {
                    tx: hex(&p["tx"], "post.tx")?,
                    sig: if p["sig"].is_null() { None } else { Some(h64(&p["sig"], "post.sig")?) },
                    switch: p["switch"].as_bool().unwrap_or(false),
                })
            })
            .collect::<R<_>>()?;
        let st = &v["start"];
        let start = Start { parent: h32(&st["parent"], "start.parent")?, tip: anchor_of(&st["tip"], "start.tip")? };
        let next_era = if v["next_era"].is_null() { None } else { Some(era(&v["next_era"])?) };
        Ok((
            EndorseWitness { committee: committee(&v["committee"])?, era: era(&v["era"])?, next_era, start, posts },
            anchor_of(&v["anchor"], "anchor")?,
        ))
    }

    fn anchor_of(a: &Value, what: &str) -> R<Anchor> {
        Ok(Anchor { block_id: num(&a["block_id"], &format!("{what}.block_id"))?, block_hash: h32(&a["block_hash"], &format!("{what}.block_hash"))? })
    }

    fn signed(v: &Value) -> R<SignedTx> {
        Ok(SignedTx { era: era(&v["era"])?, tx: hex(&v["tx"], "tx")?, sig: h64(&v["sig"], "sig")? })
    }

    pub fn parse(v: &Value) -> R<Parsed> {
        Ok(match v["kind"].as_str().ok_or("kind")? {
            "update" => {
                let (w, a) = endorse(v)?;
                Parsed::Update(w, a)
            }
            "checkpoint" => {
                let (witness, anchor) = endorse(v)?;
                Parsed::Aux(AuxInput::Checkpoint { witness, anchor })
            }
            "rotation" => {
                let c = &v["config"];
                Parsed::Aux(AuxInput::Rotation(RotationWitness {
                    committee: committee(&v["committee"])?,
                    era: era(&v["era"])?,
                    tx: hex(&c["tx"], "config.tx")?,
                    sigs: c["sigs"]
                        .as_array()
                        .ok_or("config.sigs")?
                        .iter()
                        .map(|s| Ok(IndexedSig { index: u16::try_from(num(&s["index"], "sig.index")?).map_err(|_| "index".to_string())?, sig: h64(&s["sig"], "sig")? }))
                        .collect::<R<_>>()?,
                }))
            }
            "equivocation" => Parsed::Aux(AuxInput::Equivocation(EquivocationWitness { a: signed(&v["a"])?, b: signed(&v["b"])? })),
            "post" => Parsed::Aux(AuxInput::Post(signed(&v["post"])?)),
            k => return Err(format!("unknown kind {k}")),
        })
    }
}
