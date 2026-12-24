// SPDX-License-Identifier: MIT OR Apache-2.0
//! G2-lite guest with ACCREDITED endorsements (branch `seqsig-accredited`).
//!
//! Input: the TrustedTip guest's input (`u32le(len) | outbound_core::update::encode_input`), then
//! `u32le(len) | borsh(l1sig_core::EndorseWitness)`.
//!
//! 1. Exactly what `outbound_guest_trusted_tip` does: `update::<TrustedTip>` (block linkage and
//!    hashes, extraction, the claim accumulator, and by default verifying each private transaction's
//!    LEZ v0.4.1 privacy receipt via `env::verify`, or `SequencerTrusted` if built with
//!    `unchecked-private`); the batch must end at the block the finality witness names.
//! 2. Then `l1sig_core::check_endorsement`, anchored at THAT block (id and hash from the TrustedTip run,
//!    never from the witness): Logos Blockchain channel inscriptions, the first carrying the block and
//!    each later one on the previous one's MsgId, signed (Ed25519 `verify_strict` over the Blake2b-256
//!    transaction hash, in the witness's era format) by at least the committee's threshold of DISTINCT
//!    accredited keys, each on a block that extends the LEZ chain from that block.
//! 3. Journal: `abi.encode(UpdateJournal)` (what `BridgeVault.update` takes) followed by
//!    `l1sig_core::update_tail` (608 bytes: committee hash, threshold, committee size, signer bitmap,
//!    run hash, channel, era, block id, block hash, anchor MsgId, last MsgId, start parent and tip, last era and its
//!    endorsers, LEZ timestamps, run length). The gate checks the
//!    committee hash, channel and era against its own and the signers against its ejections, keeps the
//!    tail for the contest window, verifies the seal over sha256 of the whole journal, and hands the
//!    vault only the first part.
//!
//! Any refusal panics: no journal. Stdout (not the journal): borsh `(u64 endorsement-check cycles, u32
//! posts, u32 distinct endorsers, u64 inscription bytes)` for the host's measurements.

use l1sig_core::{Anchor, EndorseWitness, check_endorsement, update_tail};
#[allow(unused_imports)]
use outbound_core::{
    PRIVACY_PRESERVING_CIRCUIT_ID,
    finality::{BlockRef, TrustedTip},
    update::{JOURNAL_VERSION, Meter, ReceiptVerifier, WitnessedAcc, decode_input, update},
};
use risc0_zkvm::{guest::env, sha::Digest};
use std::io::Write as _;

#[derive(Default)]
#[allow(dead_code)]
struct Zk;

#[cfg(feature = "unchecked-private")]
type Receipts = outbound_core::update::SequencerTrusted;
#[cfg(not(feature = "unchecked-private"))]
type Receipts = Zk;

impl ReceiptVerifier for Zk {
    fn verify(&mut self, journal: &[u8], _proof: &[u8]) -> bool {
        env::verify(Digest::from_bytes(PRIVACY_PRESERVING_CIRCUIT_ID), journal).is_ok()
    }
}

struct Cycles;

impl Meter for Cycles {
    fn cycles(&self) -> u64 {
        env::cycle_count()
    }
}

fn read_blob() -> Vec<u8> {
    let mut len = [0u8; 4];
    env::read_slice(&mut len);
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    env::read_slice(&mut buf);
    buf
}

fn main() {
    let buf = read_blob();
    let (header, blocks) = decode_input(&buf).unwrap_or_else(|e| panic!("G2 refused: {e}"));
    let tip: BlockRef = borsh::from_slice(&header.finality).unwrap_or_else(|_| panic!("G2 refused: finality witness"));
    let prev_tip = header.prev.tip;
    let mut acc = WitnessedAcc::new(header.prev.claim_acc, header.inserts.clone());
    let input = outbound_core::update::UpdateInput { prev: header.prev, view: header.view, finality: header.finality, blocks };
    let mut receipts = Receipts::default();
    let out = update::<TrustedTip>(&input, &mut acc, &mut receipts, &Cycles).unwrap_or_else(|e| panic!("G2 refused: {e}"));
    assert!(acc.leftover() == 0, "G2 refused: unused accumulator witnesses");

    let mut w: EndorseWitness = borsh::from_slice(&read_blob()).unwrap_or_else(|_| panic!("l1sig refused: witness does not decode"));
    // The run starts at the previous G2 tip (the gate's checkpoint block): from the TrustedTip input, never
    // from the witness. Its first post's parent (`w.start.parent`) is committed, and the gate compares it
    // with its `checkpointMsg`.
    w.start.tip = Anchor { block_id: prev_tip.id, block_hash: prev_tip.hash };
    let anchor = Anchor { block_id: tip.id, block_hash: tip.hash };
    let bytes: u64 = w.posts.iter().map(|p| p.tx.len() as u64).sum();
    let c0 = env::cycle_count();
    let e = check_endorsement(&w, &anchor).unwrap_or_else(|err| panic!("l1sig refused: {err}"));
    let c1 = env::cycle_count();

    let mut journal = out.journal.abi_encode(JOURNAL_VERSION);
    journal.extend_from_slice(&update_tail(&e));
    env::commit_slice(&journal);
    let _ = env::stdout().write_all(&borsh::to_vec(&(c1 - c0, w.posts.len() as u32, e.signers(), bytes)).unwrap_or_default());
}
