// SPDX-License-Identifier: MIT OR Apache-2.0
//! The statement's second version: the run starts at the gate's last checkpoint (continuity), is
//! published by its run hash, may cross an era boundary, and commits LEZ timestamps. REAL data first:
//! `testdata/testnet-0101-run3.json`, the shortest run of the two-day window (read 2026-11-18) that
//! reaches all four accredited keys of the public LEZ testnet's channel.

mod common;
use common::*;
use l1sig_core::*;

struct Real {
    tx: Vec<u8>,
    sig: [u8; 64],
    signer_index: usize,
    lez_id: u64,
    lez_hash: [u8; 32],
}

fn run3() -> (Committee, Vec<Real>) {
    let d = json("testnet-0101-run3.json");
    let c = Committee {
        channel: h32(d["channel"].as_str().unwrap()),
        config_id: h32(d["committee"]["config_tip"].as_str().unwrap()),
        threshold: 3,
        keys: d["committee"]["keys"].as_array().unwrap().iter().map(|k| h32(k.as_str().unwrap())).collect(),
    };
    let posts = d["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| Real {
            tx: hex(p["tx"].as_str().unwrap()),
            sig: h64(p["signature"].as_str().unwrap()),
            signer_index: p["signer_index"].as_u64().unwrap() as usize,
            lez_id: p["lez_block_id"].as_u64().unwrap(),
            lez_hash: h32(p["lez_block_hash"].as_str().unwrap()),
        })
        .collect();
    (c, posts)
}

fn real_witness(c: &Committee, posts: &[Real], signed: &[usize]) -> EndorseWitness {
    ew(c.clone(), Era::V034, posts.iter().enumerate().map(|(i, r)| pp(r.tx.clone(), signed.contains(&i).then_some(r.sig))).collect())
}

#[test]
fn a_real_run_reaches_the_channels_real_threshold() {
    let (c, posts) = run3();
    assert_eq!(posts.iter().map(|p| p.signer_index).collect::<Vec<_>>(), [3, 2, 2, 2, 2, 2, 2, 0, 1]);
    assert_eq!(posts[0].lez_id, 82908);
    // anchored at its first post (LEZ 82908); endorsements by keys 3, 2 and 0: the REAL threshold 3
    let w = real_witness(&c, &posts[..8], &[0, 1, 7]);
    let e = check_endorsement(&w, &Anchor { block_id: 82908, block_hash: posts[0].lez_hash }).unwrap();
    assert_eq!(e.signer_bitmap, 0b1101);
    assert_eq!(e.run.len(), 8);
    assert_eq!((e.extended, e.skipped), (8, 0));
    assert!(e.min_counted_ts >= e.anchor_ts);
    // all four
    let w = real_witness(&c, &posts, &[0, 1, 7, 8]);
    assert_eq!(check_endorsement(&w, &Anchor { block_id: 82908, block_hash: posts[0].lez_hash }).unwrap().signers(), 4);
}

#[test]
fn a_real_run_with_a_prefix_from_the_last_checkpoint() {
    let (c, posts) = run3();
    // the gate's checkpoint is LEZ 82908's post; the update ends at 82910: posts 82909 and 82910 lead
    // there unsigned (only their MsgIds are hashed), endorsements at 82910 (key 2), 82915 (key 0), 82916 (key 1)
    let start = Start {
        parent: parse_post(&Era::V034, &posts[0].tx).unwrap().msg_id,
        tip: Anchor { block_id: 82908, block_hash: posts[0].lez_hash },
    };
    let mut w = real_witness(&c, &posts[1..], &[1, 6, 7]);
    w.start = start;
    let a = Anchor { block_id: 82910, block_hash: posts[2].lez_hash };
    let e = check_endorsement(&w, &a).unwrap();
    assert_eq!(e.signer_bitmap, 0b0111);
    assert_eq!(e.start, start);
    assert_eq!(e.run.len(), 8);
    assert_eq!(e.run[0], (2, false, parse_post(&Era::V034, &posts[1].tx).unwrap().msg_id));
    // a counted post in the prefix (before N's post) is refused
    let mut w2 = real_witness(&c, &posts[1..], &[0, 1, 6, 7]);
    w2.start = start;
    assert_eq!(check_endorsement(&w2, &a), Err(Error::BeforeAnchor { post: 0 }));
    // continuity: a run that does not start at the gate's checkpoint is refused at its first post
    let mut w3 = w.clone();
    w3.start.parent[0] ^= 1;
    assert_eq!(check_endorsement(&w3, &a), Err(Error::BrokenChain { post: 0 }));
    // ...and the fold must start at the checkpoint's block
    let mut w4 = w.clone();
    w4.start.tip.block_hash[0] ^= 1;
    assert!(check_endorsement(&w4, &a).is_err());
}

#[test]
fn an_era_boundary_inside_the_run() {
    // SYNTHETIC: blocks 50..53, the first two in the rc3 test format, the last two under a new digest
    let next = Era::Forked([0x22; 32]);
    let c = committee(&[1, 2, 3, 4], 3, [0xcf; 32]);
    let (b50, h50) = block(50, [0x5a; 32], b"a");
    let (b51, h51) = block(51, h50, b"b");
    let (b52, h52) = block(52, h51, b"c");
    let (b53, _) = block(53, h52, b"d");
    let p50 = post(&RC3, CHANNEL, &b50, [0x77; 32], 1);
    let p51 = post(&RC3, CHANNEL, &b51, p50.msg_id, 2);
    let p52 = post(&next, CHANNEL, &b52, p51.msg_id, 3);
    let p53 = post(&next, CHANNEL, &b53, p52.msg_id, 4);
    let start = Start { parent: [0x77; 32], tip: Anchor { block_id: 49, block_hash: [0x5a; 32] } };
    let posts = vec![
        pp(p50.tx.clone(), Some(p50.sig)),
        pp(p51.tx.clone(), None),
        Post { tx: p52.tx.clone(), sig: Some(p52.sig), switch: true },
        pp(p53.tx.clone(), Some(p53.sig)),
    ];
    let w = EndorseWitness { committee: c.clone(), era: RC3, next_era: Some(next), start, posts: posts.clone() };
    let e = check_endorsement(&w, &Anchor { block_id: 50, block_hash: h50 }).unwrap();
    assert_eq!(e.era, DIGEST);
    assert_eq!(e.last_era, [0x22; 32]);
    assert_eq!(e.signer_bitmap, 0b1101);
    assert_eq!(e.last_era_bitmap, 0b1100, "keys of seeds 3 and 4 signed in the new era");
    // no next era given, two switches, a switch to the same era
    let w2 = EndorseWitness { next_era: None, ..w.clone() };
    assert_eq!(check_endorsement(&w2, &Anchor { block_id: 50, block_hash: h50 }), Err(Error::BadEraSwitch));
    let mut w3 = w.clone();
    w3.posts[3].switch = true;
    assert_eq!(check_endorsement(&w3, &Anchor { block_id: 50, block_hash: h50 }), Err(Error::BadEraSwitch));
    let w4 = EndorseWitness { next_era: Some(RC3), ..w.clone() };
    assert_eq!(check_endorsement(&w4, &Anchor { block_id: 50, block_hash: h50 }), Err(Error::BadEraSwitch));
    // a new-era post read as old: refused
    let mut w5 = w.clone();
    w5.posts[2].switch = false;
    assert_eq!(check_endorsement(&w5, &Anchor { block_id: 50, block_hash: h50 }), Err(Error::WrongEra));
    // the NEXT update after the gate rotated its era: its run starts right after N's post (block 50), so its
    // first post (51) is still in the old format and the boundary is inside it
    let next_start = Start { parent: p50.msg_id, tip: Anchor { block_id: 50, block_hash: h50 } };
    let posts2 = vec![
        pp(p51.tx.clone(), Some(p51.sig)),
        Post { tx: p52.tx.clone(), sig: Some(p52.sig), switch: true },
        pp(p53.tx.clone(), Some(p53.sig)),
    ];
    let w6 = EndorseWitness { committee: c.clone(), era: RC3, next_era: Some(next), start: next_start, posts: posts2 };
    let e6 = check_endorsement(&w6, &Anchor { block_id: 51, block_hash: h51 }).unwrap();
    assert_eq!((e6.era, e6.last_era), (DIGEST, [0x22; 32]), "starts in the previous era, ends in the current one");
    assert_eq!(e6.signers(), 3);
    // no boundary: last era = era, and the last-era bitmap is every endorser
    let (made, a, _) = run(&RC3, 500, &[1, 2, 3], [0x77; 32]);
    let e = check_endorsement(&witness(&c, RC3, &made, &[true, true, true]), &a).unwrap();
    assert_eq!((e.last_era, e.last_era_bitmap), (DIGEST, e.signer_bitmap));
}

#[test]
fn timestamps_are_the_inscribed_blocks() {
    let c = committee(&[1, 2, 3], 2, [0xcf; 32]);
    let (made, a, _) = run(&RC3, 700, &[1, 1, 2], [0x77; 32]);
    let e = check_endorsement(&witness(&c, RC3, &made, &[false, true, true]), &a).unwrap();
    assert_eq!(e.anchor_ts, 1_800_000_000_700);
    assert_eq!(e.min_counted_ts, 1_800_000_000_701);
}

#[test]
fn one_signed_post_is_kind_4() {
    let (b, _) = block(9, [1; 32], b"x");
    let p = post(&RC3, CHANNEL, &b, [0x42; 32], 3);
    let w = SignedTx { era: RC3, tx: p.tx.clone(), sig: p.sig };
    let j = aux_journal(&AuxInput::Post(w.clone())).unwrap();
    assert_eq!(j.len(), 160);
    assert_eq!(j[31], KIND_POST);
    assert_eq!(&j[32..64], &CHANNEL);
    assert_eq!(&j[64..96], &pk(3));
    assert_eq!(&j[96..128], &[0x42; 32]);
    assert_eq!(&j[128..160], &p.msg_id);
    let mut bad = w;
    bad.sig[1] ^= 1;
    assert_eq!(aux_journal(&AuxInput::Post(bad)), Err(Error::BadSignature { post: 0 }));
}
