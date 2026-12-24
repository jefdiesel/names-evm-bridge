// SPDX-License-Identifier: MIT OR Apache-2.0
#![allow(dead_code)]
//! Shared by the tests: fixtures, hex, and SYNTHETIC posts (throwaway keys from fixed seeds, LEZ blocks
//! made up here) in the node's own encoding.

use ed25519_dalek::{Signer as _, SigningKey};
use l1sig_core::*;

pub fn hex(s: &str) -> Vec<u8> {
    assert!(s.len() % 2 == 0, "odd hex");
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex")).collect()
}

pub fn h32(s: &str) -> [u8; 32] {
    hex(s).try_into().expect("32 bytes")
}

pub fn h64(s: &str) -> [u8; 64] {
    hex(s).try_into().expect("64 bytes")
}

pub fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn json(name: &str) -> serde_json::Value {
    let p = format!("{}/testdata/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&p).expect("fixture")).expect("json")
}

pub fn node_vector(set: &str, name: &str) -> Vec<u8> {
    hex(json("node-op-vectors.json")[set][name].as_str().expect("vector"))
}

/// The test fork digest of the node's transaction fixtures (`FORK_DIGEST`, `[0x11; 32]`).
pub const DIGEST: [u8; 32] = [0x11; 32];
pub const RC3: Era = Era::Forked(DIGEST);
pub const CHANNEL: [u8; 32] = [0xc4; 32];

pub fn sk(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

pub fn pk(seed: u8) -> [u8; 32] {
    sk(seed).verifying_key().to_bytes()
}

pub fn committee(seeds: &[u8], threshold: u16, config_id: [u8; 32]) -> Committee {
    Committee { channel: CHANNEL, config_id, threshold, keys: seeds.iter().map(|s| pk(*s)).collect() }
}

/// A borsh LEZ block with a correct hash: header {id, prev, hash, timestamp}, `body`, status 0.
pub fn block(id: u64, prev: [u8; 32], body: &[u8]) -> (Vec<u8>, [u8; 32]) {
    let mut b = Vec::new();
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(&prev);
    b.extend_from_slice(&[0u8; 32]);
    b.extend_from_slice(&(1_800_000_000_000u64 + id).to_le_bytes());
    b.extend_from_slice(body);
    b.push(0);
    let h = sha256(&[LEZ_BLOCK_TAG, &b[..40], &b[72..b.len() - 1]]);
    b[40..72].copy_from_slice(&h);
    (b, h)
}

/// The ChannelInscribe payload (without the opcode).
pub fn inscription_op(channel: [u8; 32], payload: &[u8], parent: [u8; 32], signer: [u8; 32]) -> Vec<u8> {
    let mut op = channel.to_vec();
    op.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    op.extend_from_slice(payload);
    op.extend_from_slice(&parent);
    op.extend_from_slice(&signer);
    op
}

/// `[digest ||] 0x02 || 0x11 || inscription || <the node's TRANSFER fixture as the fee op>`, as the
/// sequencer builds it (inscription first, then the fee transfer).
pub fn tx_with(era: &Era, op: &[u8], fee: &[u8]) -> Vec<u8> {
    let mut tx = match era {
        Era::V034 => Vec::new(),
        Era::Forked(d) => d.to_vec(),
    };
    tx.push(2);
    tx.push(OP_INSCRIBE);
    tx.extend_from_slice(op);
    tx.extend_from_slice(fee);
    tx
}

pub fn fee() -> Vec<u8> {
    node_vector("rc3", "TRANSFER_HEX")
}

pub struct Made {
    pub tx: Vec<u8>,
    pub sig: [u8; 64],
    pub msg_id: [u8; 32],
}

/// A post of `payload` at `parent`, signed by `seed` over its transaction hash.
pub fn post(era: &Era, channel: [u8; 32], payload: &[u8], parent: [u8; 32], seed: u8) -> Made {
    let op = inscription_op(channel, payload, parent, pk(seed));
    let tx = tx_with(era, &op, &fee());
    let sig = sk(seed).sign(&tx_hash(&tx)).to_bytes();
    Made { tx, sig, msg_id: blake2b256(&[&op]) }
}

/// A run of posts carrying LEZ blocks n, n+1, ... on one channel lineage, the k-th signed by
/// `seeds[k]`. Returns the posts (all with their signature), the anchor (block n) and the blocks.
pub fn run(era: &Era, n: u64, seeds: &[u8], parent0: [u8; 32]) -> (Vec<Made>, Anchor, Vec<Vec<u8>>) {
    let mut prev_block = [0x5a; 32];
    let mut parent = parent0;
    let mut out = Vec::new();
    let mut blocks = Vec::new();
    let mut anchor = None;
    for (k, s) in seeds.iter().enumerate() {
        let (b, h) = block(n + k as u64, prev_block, &[k as u8; 40]);
        if k == 0 {
            anchor = Some(Anchor { block_id: n, block_hash: h });
        }
        let m = post(era, CHANNEL, &b, parent, *s);
        parent = m.msg_id;
        prev_block = h;
        blocks.push(b);
        out.push(m);
    }
    (out, anchor.expect("one post"), blocks)
}

/// Witness posts from a run: signatures kept only where `signed[k]`; the run starts where its first
/// post does (`start_of`).
pub fn witness(c: &Committee, era: Era, made: &[Made], signed: &[bool]) -> EndorseWitness {
    ew(c.clone(), era, made.iter().zip(signed).map(|(m, s)| pp(m.tx.clone(), s.then_some(m.sig))).collect())
}

pub fn pp(tx: Vec<u8>, sig: Option<[u8; 64]>) -> Post {
    Post { tx, sig, switch: false }
}

/// The start a run's first post implies: its parent, and the block its LEZ block builds on (zeros if
/// the first post is not a LEZ block).
pub fn start_of(era: &Era, tx: &[u8]) -> Start {
    let ins = parse_post(era, tx).expect("first post");
    let tip = lez_header(ins.payload).map_or(Anchor { block_id: 0, block_hash: [0; 32] }, |h| Anchor {
        block_id: h.block_id.wrapping_sub(1),
        block_hash: h.prev,
    });
    Start { parent: ins.parent, tip }
}

/// A one-era witness starting where its first post does.
pub fn ew(committee: Committee, era: Era, posts: Vec<Post>) -> EndorseWitness {
    let start = posts.first().map_or(Start { parent: [0; 32], tip: Anchor { block_id: 0, block_hash: [0; 32] } }, |p| start_of(&era, &p.tx));
    EndorseWitness { committee, era, next_era: None, start, posts }
}

/// A ChannelConfig transaction (`[digest ||] 0x01 || 0x10 || payload`) and its op id.
pub fn config_tx(era: &Era, channel: [u8; 32], parent: [u8; 32], keys: &[[u8; 32]], ct: u16, tt: u16) -> (Vec<u8>, [u8; 32]) {
    let mut op = channel.to_vec();
    op.extend_from_slice(&parent);
    op.extend_from_slice(&(keys.len() as u16).to_le_bytes());
    for k in keys {
        op.extend_from_slice(k);
    }
    op.extend_from_slice(&900u32.to_le_bytes());
    op.extend_from_slice(&150u32.to_le_bytes());
    op.extend_from_slice(&ct.to_le_bytes());
    op.extend_from_slice(&tt.to_le_bytes());
    let mut tx = match era {
        Era::V034 => Vec::new(),
        Era::Forked(d) => d.to_vec(),
    };
    tx.push(1);
    tx.push(OP_CONFIG);
    tx.extend_from_slice(&op);
    (tx, blake2b256(&[&op]))
}

pub fn sign_tx(seed: u8, tx: &[u8]) -> [u8; 64] {
    sk(seed).sign(&tx_hash(tx)).to_bytes()
}
