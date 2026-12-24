// SPDX-License-Identifier: MIT OR Apache-2.0
//! The accredited-checkpoint route's aux guest (branch `seqsig-accredited`). Input `u32le(len) |
//! borsh(l1sig_core::AuxInput)`, one of:
//! - `Rotation`: a ChannelConfig op on the committee's config tip, signed by exactly its threshold
//!   (distinct ascending indexes, `verify_strict` over the transaction hash); the new committee well
//!   formed. Journal kind 1 (`l1sig_core::rotation_journal`, carries the new keys).
//! - `Equivocation`: two posts, each signed by its signer, same channel, signer and parent, different
//!   MsgIds. Journal kind 2 (192 bytes).
//! - `Checkpoint`: a quorum's endorsement of (block id, hash) given in the input, on its own (no G2
//!   state). Journal kind 3 (384 bytes: the kind, then the update tail's 11 words).
//! Refuses (panics) on anything else. Stdout: u64le cycles of the check.

use l1sig_core::{AuxInput, aux_journal};
use risc0_zkvm::guest::env;
use std::io::Write as _;

fn main() {
    let mut len = [0u8; 4];
    env::read_slice(&mut len);
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    env::read_slice(&mut buf);
    let input: AuxInput = borsh::from_slice(&buf).unwrap_or_else(|_| panic!("l1sig aux refused: does not decode"));
    let c0 = env::cycle_count();
    let j = aux_journal(&input).unwrap_or_else(|e| panic!("l1sig aux refused: {e}"));
    let c1 = env::cycle_count();
    env::commit_slice(&j);
    let _ = env::stdout().write_all(&(c1 - c0).to_le_bytes());
}
