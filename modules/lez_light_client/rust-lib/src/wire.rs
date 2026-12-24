// SPDX-License-Identifier: MIT OR Apache-2.0
//! The transactions the module sends, as the CLI builds them (`lez-bridge/cli/src/attest.rs`,
//! `update_public` and `CloseJob`): the borsh `AttestMessage::Instruction(…)` and the mentions,
//! in the CLI's order, each selecting the attestation program's actor state. The signer is the
//! operator, signing; every PDA is mentioned without signing (`AccountIdentity::PublicNoSign`).
//! Root mention 0. The payer is the operator, named explicitly: the CLI's `send_tx(…, None)` lets
//! the wallet pick the first funded signer, which is the same account, but lez_core never has to
//! guess it here.
//!
//! `tests_send.rs` builds the same transactions the CLI's way from the beacon API's own SSZ and
//! compares bytes and mentions.

use eth_attest_core::{
    Instruction as AttestInstruction, InstanceConfig, KeyWitnesses, LcSummary, Message as AttestMessage, PeriodJob, anchor_address, job_address, store_address,
};
use lee_core::account::AccountId;

use crate::lez::{Mention, PublicTx};

fn mention(account: &AccountId, signs: bool, program: &AccountId) -> Mention {
    Mention { account: *account.value(), signs, program: *program.value() }
}

/// The anchor PDAs of `next` when its finalized header is not `prev`'s (the CLI's `anchors_of`).
pub fn anchors_of(program: &AccountId, instance: &[u8; 32], prev: &LcSummary, next: &LcSummary) -> Vec<Mention> {
    if next.finalized == prev.finalized {
        return Vec::new();
    }
    next.finalized.anchors().iter().map(|a| mention(&anchor_address(program, instance, a), false, program)).collect()
}

/// The operator (`signer`) pays the fee.
fn tx(signer: &AccountId, accounts: Vec<Mention>, message: &AttestMessage) -> Result<PublicTx, String> {
    Ok(PublicTx { accounts, root_mention: 0, message: borsh::to_vec(message).map_err(|e| e.to_string())?, payer_hex: lc_follower::codec::hex(signer.value()), fee_params_json: String::new() })
}

/// `UpdatePublic`: `[signer, store, anchors of next]`.
#[allow(clippy::too_many_arguments)]
pub fn update_public(program: &AccountId, instance: &[u8; 32], signer: &AccountId, config: InstanceConfig, prev: LcSummary, committee: Vec<u8>, keys: KeyWitnesses, update: Vec<u8>, next: &LcSummary) -> Result<PublicTx, String> {
    let mut accounts = vec![mention(signer, true, program), mention(&store_address(program, instance), false, program)];
    accounts.extend(anchors_of(program, instance, &prev, next));
    tx(signer, accounts, &AttestMessage::Instruction(AttestInstruction::UpdatePublic { config, prev, committee, keys, update }))
}

/// `PeriodBegin`: `[signer, job, store]`.
pub fn period_begin(program: &AccountId, instance: &[u8; 32], signer: &AccountId, job_pda: &AccountId, config: InstanceConfig, prev: LcSummary, update: Vec<u8>) -> Result<PublicTx, String> {
    let accounts = vec![mention(signer, true, program), mention(job_pda, false, program), mention(&store_address(program, instance), false, program)];
    tx(signer, accounts, &AttestMessage::Instruction(AttestInstruction::PeriodBegin { config, prev, update }))
}

/// `PeriodFinish`: `[signer, store, job, anchors of job.next]`.
pub fn period_finish(program: &AccountId, instance: &[u8; 32], signer: &AccountId, job_pda: &AccountId, job: PeriodJob, committee: Vec<u8>, keys: KeyWitnesses) -> Result<PublicTx, String> {
    let mut accounts = vec![mention(signer, true, program), mention(&store_address(program, instance), false, program), mention(job_pda, false, program)];
    accounts.extend(anchors_of(program, instance, &job.prev, &job.next));
    tx(signer, accounts, &AttestMessage::Instruction(AttestInstruction::PeriodFinish { job, committee, keys }))
}

/// `CloseJob`: `[signer, job, store]`.
pub fn close_job(program: &AccountId, instance: &[u8; 32], signer: &AccountId, job_id: [u8; 32]) -> Result<PublicTx, String> {
    let job = job_address(program, &job_id);
    let accounts = vec![mention(signer, true, program), mention(&job, false, program), mention(&store_address(program, instance), false, program)];
    tx(signer, accounts, &AttestMessage::Instruction(AttestInstruction::CloseJob { job_id }))
}
