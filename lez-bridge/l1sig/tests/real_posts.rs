// SPDX-License-Identifier: MIT OR Apache-2.0
//! The seven REAL posts of the public LEZ testnet's channel 0101... (LEZ blocks 83003 and 83047-83052,
//! node 0.3.4 format, read 2026-11-18; `testdata/testnet-0101-posts.json`, written by
//! `tools/make-fixtures.py`). Everything is recomputed here from the canonical transaction bytes; the
//! node's reported transaction hash and the Python reference's MsgId are only compared with.
//!
//! Limits of the real data: 83047-83052 carry signatures of two distinct keys (indexes 0 and 2), so a
//! real run reaches 2 endorsers, not the channel's threshold of 3; there is no real config op and no
//! post in the forked (0.3.5+) format. Those cases are in `synthetic.rs`.

mod common;
use common::*;
use l1sig_core::*;

struct Real {
    lez_id: u64,
    tx: Vec<u8>,
    sig: [u8; 64],
    tx_hash: [u8; 32],
    signer: [u8; 32],
    parent: [u8; 32],
    msg_id: [u8; 32],
    lez_hash: [u8; 32],
    lez_prev: [u8; 32],
    signer_index: usize,
}

fn real() -> (Committee, Vec<Real>) {
    let d = json("testnet-0101-posts.json");
    let keys: Vec<[u8; 32]> = d["committee"]["keys"].as_array().unwrap().iter().map(|k| h32(k.as_str().unwrap())).collect();
    let c = Committee {
        channel: h32(d["channel"].as_str().unwrap()),
        config_id: [0; 32], // not recorded; the endorsement check does not read it
        threshold: d["committee"]["configuration_threshold"].as_u64().unwrap() as u16,
        keys,
    };
    let posts = d["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let s = |k: &str| p[k].as_str().unwrap().to_string();
            Real {
                lez_id: p["lez_block_id"].as_u64().unwrap(),
                tx: hex(&s("tx")),
                sig: h64(&s("signature")),
                tx_hash: h32(&s("tx_hash")),
                signer: h32(&s("signer")),
                parent: h32(&s("parent")),
                msg_id: h32(&s("msg_id")),
                lez_hash: h32(&s("lez_block_hash")),
                lez_prev: h32(&s("lez_prev_hash")),
                signer_index: p["signer_index"].as_u64().unwrap() as usize,
            }
        })
        .collect();
    (c, posts)
}

fn anchor_of(r: &Real) -> Anchor {
    Anchor { block_id: r.lez_id, block_hash: r.lez_hash }
}

#[test]
fn committee_of_the_testnet_channel_is_well_formed() {
    let (c, posts) = real();
    assert_eq!(c.keys.len(), 4);
    assert_eq!(c.threshold, 3);
    c.check().unwrap();
    assert_eq!(posts.len(), 7);
    assert_eq!(posts.iter().map(|p| p.lez_id).collect::<Vec<_>>(), [83003, 83047, 83048, 83049, 83050, 83051, 83052]);
}

#[test]
fn every_real_post_verifies() {
    let (c, posts) = real();
    for r in &posts {
        let ins = parse_post(&Era::V034, &r.tx).unwrap();
        assert_eq!(ins.tx_hash, r.tx_hash, "LEZ {}: tx hash recomputed = the node's", r.lez_id);
        assert_eq!(ins.channel, c.channel);
        assert_eq!(ins.signer, r.signer);
        assert_eq!(ins.parent, r.parent);
        assert_eq!(ins.msg_id, r.msg_id, "LEZ {}: MsgId = the Python reference's", r.lez_id);
        assert_eq!(c.index_of(&ins.signer), Some(r.signer_index));
        assert!(verify(&ins.signer, &ins.tx_hash, &r.sig), "LEZ {}: signature", r.lez_id);
        let h = lez_header(ins.payload).unwrap();
        assert!(h.hash_ok, "LEZ {}: block hash recomputes", r.lez_id);
        assert_eq!((h.block_id, h.hash, h.prev), (r.lez_id, r.lez_hash, r.lez_prev));
        assert_eq!(*ins.payload.last().unwrap(), 0, "posted as Pending");
    }
    // Values the study printed (SEQUENCER-SIGNATURES-STUDY.md §7).
    assert_eq!(hexs(&posts[0].tx_hash), "f2c9c1968192c518520e5ed2ccb289f399ebeb169f0cdb2905e1a6ce08628975");
    assert!(hexs(&posts[0].msg_id).starts_with("e5f27428"));
    assert!(hexs(&posts[0].lez_hash).starts_with("3eaa4adf"));
    assert!(hexs(&posts[3].msg_id).starts_with("6b2f92f4"));
}

#[test]
fn one_bit_changes_fail() {
    let (_, posts) = real();
    for r in &posts {
        let ins = parse_post(&Era::V034, &r.tx).unwrap();
        // a bit of the signature
        for byte in [0usize, 31, 32, 63] {
            let mut s = r.sig;
            s[byte] ^= 1;
            assert!(!verify(&r.signer, &ins.tx_hash, &s), "LEZ {}: sig byte {byte}", r.lez_id);
        }
        // a bit of the transaction: the inscribed block, the parent, the signer, the fee op
        let payload_at = 2 + 32 + 4;
        let n = ins.payload.len();
        for at in [payload_at, payload_at + n / 2, payload_at + n + 3, r.tx.len() - 1] {
            let mut tx = r.tx.clone();
            tx[at] ^= 0x80;
            let bad = parse_post(&Era::V034, &tx).unwrap();
            assert_ne!(bad.tx_hash, ins.tx_hash);
            assert!(!verify(&r.signer, &bad.tx_hash, &r.sig), "LEZ {}: tx byte {at}", r.lez_id);
        }
        // a bit of the hash itself
        let mut h = ins.tx_hash;
        h[7] ^= 4;
        assert!(!verify(&r.signer, &h, &r.sig));
    }
}

#[test]
fn chain_links_across_the_handoff() {
    let (_, posts) = real();
    for w in posts[1..].windows(2) {
        assert_eq!(w[1].parent, w[0].msg_id, "MsgId chain {} -> {}", w[0].lez_id, w[1].lez_id);
        assert_eq!(w[1].lez_prev, w[0].lez_hash, "LEZ chain {} -> {}", w[0].lez_id, w[1].lez_id);
    }
    // the handoff: 83047-83049 by key 0, 83050-83052 by key 2
    assert_eq!(posts[1..].iter().map(|p| p.signer_index).collect::<Vec<_>>(), [0, 0, 0, 2, 2, 2]);
}

fn run_witness(c: &Committee, posts: &[Real], signed: &[bool]) -> EndorseWitness {
    ew(c.clone(), Era::V034, posts.iter().zip(signed).map(|(r, s)| pp(r.tx.clone(), s.then_some(r.sig))).collect())
}

#[test]
fn real_run_reaches_two_endorsers_not_three() {
    let (c, posts) = real();
    let run = &posts[1..];
    let a = anchor_of(&run[0]);
    // 83047 (key 0) and 83052 (key 2) signed; the posts between are linked by MsgId only.
    let signed = [true, false, false, false, false, true];
    let w = run_witness(&c, run, &signed);
    assert_eq!(check_endorsement(&w, &a), Err(Error::BelowThreshold { signers: 2, threshold: 3 }), "the channel's real T = 3");
    // The same posts against a HYPOTHETICAL committee with threshold 2 (same keys): accepted.
    let c2 = Committee { threshold: 2, ..c.clone() };
    let e = check_endorsement(&run_witness(&c2, run, &signed), &a).unwrap();
    assert_eq!(e.signer_bitmap, 0b0101);
    assert_eq!(e.counted, vec![(0, run[0].msg_id), (2, run[5].msg_id)]);
    assert_eq!((e.extended, e.skipped), (6, 0));
    assert_eq!(e.anchor_msg, run[0].msg_id);
    assert_eq!(e.last_msg, run[5].msg_id);
    assert_eq!(e.era, [0; 32]);
    // Anchored later (83049): 83049 and 83050 are enough.
    let e = check_endorsement(&run_witness(&c2, &run[2..4], &[true, true]), &anchor_of(&run[2])).unwrap();
    assert_eq!(e.signer_bitmap, 0b0101);
    // Every post signed: key 0 three times is refused (each key counts once, one post each).
    assert_eq!(check_endorsement(&run_witness(&c2, run, &[true; 6]), &a), Err(Error::DuplicateSigner { post: 1 }));
    // The last post must be a counted one.
    assert_eq!(check_endorsement(&run_witness(&c2, run, &[true, false, false, true, false, false]), &a), Err(Error::UnsignedLast));
}

#[test]
fn real_single_post_83003() {
    let (c, posts) = real();
    let c1 = Committee { threshold: 1, ..c };
    let e = check_endorsement(&run_witness(&c1, &posts[..1], &[true]), &anchor_of(&posts[0])).unwrap();
    assert_eq!(e.signer_bitmap, 1 << 3, "30cfd05a... is accredited index 3");
}

#[test]
fn real_refusals() {
    let (c, posts) = real();
    let run = &posts[1..];
    let c2 = Committee { threshold: 2, ..c.clone() };
    let signed = [true, false, false, false, false, true];
    let a = anchor_of(&run[0]);
    // a key outside the set: drop a12da31c... (index 0) from the committee
    let outside = Committee { keys: c.keys[1..].to_vec(), threshold: 2, ..c.clone() };
    assert_eq!(check_endorsement(&run_witness(&outside, run, &signed), &a), Err(Error::NotInCommittee { post: 0 }));
    // wrong anchor (another hash, another height)
    let mut bad = a;
    bad.block_hash[0] ^= 1;
    // (a counted post before the fold reaches the anchor is refused first; unsigned, the run never reaches it)
    assert_eq!(check_endorsement(&run_witness(&c2, run, &signed), &bad), Err(Error::BeforeAnchor { post: 0 }));
    assert_eq!(
        check_endorsement(&run_witness(&c2, run, &signed), &Anchor { block_id: 83046, ..a }),
        Err(Error::BeforeAnchor { post: 0 })
    );
    let late = [false, false, false, false, false, true];
    assert_eq!(check_endorsement(&run_witness(&c2, run, &late), &bad), Err(Error::BeforeAnchor { post: 5 }));
    // a gap in the MsgId chain (83048 left out)
    let gap: Vec<&Real> = vec![&run[0], &run[2], &run[3]];
    let w = ew(c2.clone(), Era::V034, gap.iter().enumerate().map(|(i, r)| pp(r.tx.clone(), (i != 1).then_some(r.sig))).collect());
    assert_eq!(check_endorsement(&w, &a), Err(Error::BrokenChain { post: 1 }));
    // a flipped signature bit on a counted post
    let mut w = run_witness(&c2, run, &signed);
    w.posts[5].sig.as_mut().unwrap()[10] ^= 1;
    assert_eq!(check_endorsement(&w, &a), Err(Error::BadSignature { post: 5 }));
    // a flipped bit in an UNSIGNED middle post breaks the MsgId chain at the next post
    let mut w = run_witness(&c2, run, &signed);
    let k = w.posts[2].tx.len() / 2;
    w.posts[2].tx[k] ^= 1;
    assert_eq!(check_endorsement(&w, &a), Err(Error::BrokenChain { post: 3 }));
    // another channel's committee
    let other = Committee { channel: [2; 32], ..c2.clone() };
    assert_eq!(check_endorsement(&run_witness(&other, run, &signed), &a), Err(Error::WrongChannel { post: 0 }));
    // read in the forked format: refused
    let mut w = run_witness(&c2, run, &signed);
    w.era = Era::Forked([0x11; 32]);
    assert_eq!(check_endorsement(&w, &a), Err(Error::WrongEra));
}

#[test]
fn real_posts_are_no_equivocation() {
    let (_, posts) = real();
    let st = |r: &Real| SignedTx { era: Era::V034, tx: r.tx.clone(), sig: r.sig };
    // same key (0), consecutive posts: different parents
    let w = EquivocationWitness { a: st(&posts[1]), b: st(&posts[2]) };
    assert_eq!(check_equivocation(&w), Err(Error::NotSameParent));
    // across the handoff: different keys
    let w = EquivocationWitness { a: st(&posts[3]), b: st(&posts[4]) };
    assert_eq!(check_equivocation(&w), Err(Error::NotSameSigner));
    // the same post twice
    let w = EquivocationWitness { a: st(&posts[1]), b: st(&posts[1]) };
    assert_eq!(check_equivocation(&w), Err(Error::SameMessage));
}
