// SPDX-License-Identifier: MIT OR Apache-2.0
//! SYNTHETIC cases (throwaway keys from fixed seeds, made-up LEZ blocks, the node's fork-digest format
//! with the test digest `[0x11; 32]`): what the real data cannot show, a T = 3 quorum, the fold's
//! skipped posts, rotations, and equivocation evidence.

mod common;
use common::*;
use l1sig_core::*;

const CFG0: [u8; 32] = [0xcf; 32];

fn c4() -> Committee {
    committee(&[1, 2, 3, 4], 3, CFG0)
}

#[test]
fn three_of_four_with_handoffs() {
    let c = c4();
    // blocks N..N+4 signed by keys 1,1,2,2,4 (seeds); endorsements on N (seed 1), N+2 (seed 2), N+4 (seed 4)
    let (made, a, _) = run(&RC3, 500, &[1, 1, 2, 2, 4], [0x77; 32]);
    let w = witness(&c, RC3, &made, &[true, false, true, false, true]);
    let e = check_endorsement(&w, &a).unwrap();
    assert_eq!(e.signer_bitmap, 0b1011);
    assert_eq!(e.signers(), 3);
    assert_eq!(e.counted, vec![(0, made[0].msg_id), (1, made[2].msg_id), (3, made[4].msg_id)]);
    assert_eq!((e.extended, e.skipped), (5, 0));
    assert_eq!(e.era, DIGEST);
    assert_eq!(e.anchor_msg, made[0].msg_id);
    assert_eq!(e.last_msg, made[4].msg_id);
    assert_eq!(e.committee_hash, c.hash());
    // the tail carries all of it, in the gate's order
    let t = update_tail(&e);
    assert_eq!(&t[..32], &c.hash());
    assert_eq!(t[63], 3);
    assert_eq!(t[95], 4);
    assert_eq!(t[127], 0b1011);
    assert_eq!(&t[128..160], &e.run_hash());
    assert_eq!(&t[160..192], &CHANNEL);
    assert_eq!(&t[192..224], &DIGEST);
    assert_eq!(u64::from_be_bytes(t[248..256].try_into().unwrap()), 500);
    assert_eq!(&t[256..288], &a.block_hash);
    assert_eq!(&t[288..320], &made[0].msg_id);
    assert_eq!(&t[320..352], &made[4].msg_id);
    assert_eq!(&t[352..384], &[0x77; 32], "start parent");
    assert_eq!(u64::from_be_bytes(t[408..416].try_into().unwrap()), 499, "start tip id");
    assert_eq!(&t[416..448], &[0x5a; 32], "start tip hash");
    assert_eq!(&t[448..480], &DIGEST, "last era");
    assert_eq!(t[511], 0b1011, "endorsers in the last era");
    assert_eq!(u64::from_be_bytes(t[536..544].try_into().unwrap()), 1_800_000_000_500, "N's LEZ timestamp");
    assert_eq!(u64::from_be_bytes(t[568..576].try_into().unwrap()), 1_800_000_000_500, "smallest counted timestamp");
    assert_eq!(t[607], 5, "run length");
    assert_eq!(e.run.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(), vec![(0, true), (0, false), (1, true), (1, false), (3, true)]);
    // two of four: refused
    let w = witness(&c, RC3, &made, &[true, false, true, false, false]);
    let w = EndorseWitness { posts: w.posts[..3].to_vec(), ..w };
    assert_eq!(check_endorsement(&w, &a), Err(Error::BelowThreshold { signers: 2, threshold: 3 }));
}

#[test]
fn the_fold_skips_posts_that_do_not_extend() {
    let c = c4();
    let (made, a, blocks) = run(&RC3, 10, &[1, 2], [0x77; 32]);
    // a junk post between N+1 and the next real block: same lineage (parent = N+1's MsgId), a block that
    // does not extend (wrong prev), posted by seed 3
    let (junk, _) = block(12, [0x99; 32], b"junk");
    let jp = post(&RC3, CHANNEL, &junk, made[1].msg_id, 3);
    // the next real block extends N+1, posted on top of the junk post
    let tip_hash = lez_header(&blocks[1]).unwrap().hash;
    let (b12, _) = block(12, tip_hash, b"real");
    let p12 = post(&RC3, CHANNEL, &b12, jp.msg_id, 4);
    let posts = vec![
        pp(made[0].tx.clone(), Some(made[0].sig)),
        pp(made[1].tx.clone(), Some(made[1].sig)),
        pp(jp.tx.clone(), None),
        pp(p12.tx.clone(), Some(p12.sig)),
    ];
    let w = ew(c.clone(), RC3, posts.clone());
    let e = check_endorsement(&w, &a).unwrap();
    assert_eq!((e.extended, e.skipped, e.signer_bitmap), (3, 1, 0b1011));
    // counting the junk post's signer is refused: it did not build on N
    let mut p = posts.clone();
    p[2].sig = Some(jp.sig);
    let w = ew(c.clone(), RC3, p);
    assert_eq!(check_endorsement(&w, &a), Err(Error::NotExtending { post: 2 }));
    // a block whose hash does not recompute does not extend either
    let mut bad = blocks[1].clone();
    bad[100] ^= 1; // body byte: the stored hash no longer matches
    let pb = post(&RC3, CHANNEL, &bad, made[0].msg_id, 2);
    let w = ew(c.clone(), RC3, vec![pp(made[0].tx.clone(), Some(made[0].sig)), pp(pb.tx, Some(pb.sig))]);
    assert_eq!(check_endorsement(&w, &a), Err(Error::NotExtending { post: 1 }));
    // an inscription that is not a LEZ block at all (too short) is skipped too
    let short = post(&RC3, CHANNEL, b"not a block", made[1].msg_id, 3);
    let w = ew(c, RC3, vec![
            pp(made[0].tx.clone(), Some(made[0].sig)),
            pp(made[1].tx.clone(), Some(made[1].sig)),
            pp(short.tx, Some(short.sig)),
        ]);
    assert_eq!(check_endorsement(&w, &a), Err(Error::NotExtending { post: 2 }));
}

#[test]
fn anchor_post_must_be_a_real_block() {
    let c = committee(&[1], 1, CFG0);
    let p = post(&RC3, CHANNEL, b"short", [0; 32], 1);
    let w = ew(c, RC3, vec![pp(p.tx, Some(p.sig))]);
    assert_eq!(check_endorsement(&w, &Anchor { block_id: 0, block_hash: [0; 32] }), Err(Error::NotExtending { post: 0 }));
    let empty = EndorseWitness { posts: vec![], ..w };
    assert_eq!(check_endorsement(&empty, &Anchor { block_id: 0, block_hash: [0; 32] }), Err(Error::NoPosts));
}

#[test]
fn committee_rules() {
    assert!(c4().check().is_ok());
    assert_eq!(committee(&[], 1, CFG0).check(), Err(Error::BadCommittee("size")));
    assert_eq!(committee(&[1, 2], 0, CFG0).check(), Err(Error::BadCommittee("threshold")));
    assert_eq!(committee(&[1, 2], 3, CFG0).check(), Err(Error::BadCommittee("threshold")));
    assert_eq!(committee(&[1, 2, 1], 2, CFG0).check(), Err(Error::BadCommittee("duplicate key")));
    let mut c = c4();
    c.keys.push({
        let mut k = [0u8; 32];
        k[0] = 1; // the identity point: small order
        k
    });
    assert_eq!(c.check(), Err(Error::BadCommittee("key")));
    let big: Vec<u8> = (1..=65).collect();
    assert_eq!(committee(&big, 33, CFG0).check(), Err(Error::BadCommittee("size")));
    // order matters (L1 order is kept): the same keys in another order are another committee
    let swapped = Committee { keys: vec![pk(2), pk(1), pk(3), pk(4)], ..c4() };
    assert_ne!(swapped.hash(), c4().hash());
}

/// Golden values, the same in `vault/test/L1SigGate.t.sol` (`test_GoldenHashesMatchRust`) and in
/// `tools/l1sig_ref.py` (which computed them).
#[test]
fn golden_hashes() {
    let c = Committee { channel: [1; 32], config_id: [2; 32], threshold: 3, keys: vec![[0x0a; 32], [0x0b; 32], [0x0c; 32], [0x0d; 32]] };
    assert_eq!(hexs(&c.hash()), "28013da64571dcbc76d334f46e127d1a5cce2db1fff5ee3c18eff1d397d84bd7");
    assert_eq!(
        hexs(&run_hash(&[(0, true, [0xa0; 32]), (2, false, [0xa2; 32]), (NOT_A_MEMBER, true, [0xa3; 32])])),
        "289f91c5776d1cef902ddf55508437c49ff4d717179e5c4c714166b3d76d0592"
    );
}

// ---------------------------------------------------------------------- rotation

fn rotation(c: &Committee, new_seeds: &[u8], new_t: u16, signers: &[(u16, u8)]) -> RotationWitness {
    let keys: Vec<[u8; 32]> = new_seeds.iter().map(|s| pk(*s)).collect();
    let (tx, _) = config_tx(&RC3, c.channel, c.config_id, &keys, new_t, new_t);
    RotationWitness {
        committee: c.clone(),
        era: RC3,
        sigs: signers.iter().map(|(i, s)| IndexedSig { index: *i, sig: sign_tx(*s, &tx) }).collect(),
        tx,
    }
}

#[test]
fn rotation_signed_by_the_threshold_of_the_previous_set() {
    let c = c4();
    // 4 keys (seeds 1-4, T = 3) -> keys seeds 2, 5, 6 (T = 2); signed by indexes 0, 1, 3 (seeds 1, 2, 4)
    let w = rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (3, 4)]);
    let r = check_rotation(&w).unwrap();
    let (_, id) = config_tx(&RC3, CHANNEL, CFG0, &[pk(2), pk(5), pk(6)], 2, 2);
    assert_eq!(r.new, Committee { channel: CHANNEL, config_id: id, threshold: 2, keys: vec![pk(2), pk(5), pk(6)] });
    assert_eq!(r.old_hash, c.hash());
    assert_eq!(r.new_hash, r.new.hash());
    assert_eq!(r.signer_bitmap, 0b1011);
    // the journal
    let j = rotation_journal(&r, &c.config_id);
    assert_eq!(j.len(), 32 * (11 + 3));
    assert_eq!(j[31], KIND_ROTATION);
    assert_eq!(&j[96..128], &c.hash());
    assert_eq!(&j[128..160], &r.new_hash);
    assert_eq!(&j[160..192], &CFG0);
    assert_eq!(&j[192..224], &id);
    assert_eq!(j[255], 0b1011);
    assert_eq!(j[287], 2);
    assert_eq!((j[318], j[319]), (0x01, 0x40), "the array's offset: 320 = 10 head words");
    assert_eq!(j[351], 3);
    assert_eq!(&j[352..384], &pk(2));
    assert_eq!(aux_journal(&AuxInput::Rotation(w)).unwrap(), j);

    // a chain of two: the new committee signs the next config (parent = the first config's id)
    let w2 = rotation(&r.new, &[7, 8, 9], 2, &[(0, 2), (2, 6)]);
    let r2 = check_rotation(&w2).unwrap();
    assert_eq!(r2.old_hash, r.new_hash);
    // ...and the OLD committee cannot sign it: its keys are not the new committee's
    let w3 = rotation(&r.new, &[7, 8, 9], 2, &[(0, 1), (1, 3)]);
    assert_eq!(check_rotation(&w3), Err(Error::BadSignature { post: 0 }));
    // an old committee's endorsement does not count under the new committee
    let (made, a, _) = run(&RC3, 40, &[1, 3], [0x77; 32]);
    let ew = witness(&r.new, RC3, &made, &[true, true]);
    assert_eq!(check_endorsement(&ew, &a), Err(Error::NotInCommittee { post: 0 }));
}

#[test]
fn rotation_refusals() {
    let c = c4();
    // too few, too many (L1 takes exactly the threshold)
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2)])), Err(Error::SignatureCount { got: 2, want: 3 }));
    assert_eq!(
        check_rotation(&rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (2, 3), (3, 4)])),
        Err(Error::SignatureCount { got: 4, want: 3 })
    );
    // indexes out of order or repeated
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 2, &[(1, 2), (0, 1), (3, 4)])), Err(Error::IndexOrder));
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 2, &[(0, 1), (0, 1), (3, 4)])), Err(Error::IndexOrder));
    // an index past the set; a key outside the set signing under an inside index
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (4, 9)])), Err(Error::BadIndex(4)));
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 9), (3, 4)])), Err(Error::BadSignature { post: 1 }));
    // not on the committee's config tip
    let mut w = rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (3, 4)]);
    w.committee.config_id = [0xee; 32];
    assert!(matches!(check_rotation(&w), Err(Error::WrongConfigParent)));
    // another channel
    let keys = [pk(2), pk(5)];
    let (tx, _) = config_tx(&RC3, [9; 32], CFG0, &keys, 1, 1);
    let w = RotationWitness { committee: c.clone(), era: RC3, sigs: vec![], tx };
    assert_eq!(check_rotation(&w), Err(Error::WrongChannel { post: 0 }));
    // the new committee must be well formed: a duplicated key, threshold 0, threshold > n
    assert_eq!(
        check_rotation(&rotation(&c, &[2, 5, 2], 2, &[(0, 1), (1, 2), (3, 4)])),
        Err(Error::NewCommittee("duplicate key"))
    );
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 0, &[(0, 1), (1, 2), (3, 4)])), Err(Error::NewCommittee("threshold")));
    assert_eq!(check_rotation(&rotation(&c, &[2, 5, 6], 4, &[(0, 1), (1, 2), (3, 4)])), Err(Error::NewCommittee("threshold")));
    // one bit of a signature, one bit of the op
    let mut w = rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (3, 4)]);
    w.sigs[2].sig[0] ^= 1;
    assert_eq!(check_rotation(&w), Err(Error::BadSignature { post: 3 }));
    let mut w = rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (3, 4)]);
    let k = w.tx.len() - 3;
    w.tx[k] ^= 1; // the configuration threshold's byte
    assert_eq!(check_rotation(&w), Err(Error::BadSignature { post: 0 }));
    // the wrong era
    let mut w = rotation(&c, &[2, 5, 6], 2, &[(0, 1), (1, 2), (3, 4)]);
    w.era = Era::V034;
    assert!(check_rotation(&w).is_err());
}

// ---------------------------------------------------------------------- equivocation

#[test]
fn two_posts_at_one_parent_by_one_key_is_evidence() {
    let (b1, _) = block(70, [1; 32], b"one");
    let (b2, _) = block(70, [1; 32], b"two");
    let parent = [0x42; 32];
    let p1 = post(&RC3, CHANNEL, &b1, parent, 3);
    let p2 = post(&RC3, CHANNEL, &b2, parent, 3);
    let st = |m: &Made| SignedTx { era: RC3, tx: m.tx.clone(), sig: m.sig };
    let q = check_equivocation(&EquivocationWitness { a: st(&p1), b: st(&p2) }).unwrap();
    assert_eq!(q.key, pk(3));
    assert_eq!(q.parent, parent);
    assert_eq!(q.channel, CHANNEL);
    let (lo, hi) = if p1.msg_id < p2.msg_id { (p1.msg_id, p2.msg_id) } else { (p2.msg_id, p1.msg_id) };
    assert_eq!((q.msg_lo, q.msg_hi), (lo, hi));
    // order of a and b does not matter
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p2), b: st(&p1) }).unwrap(), q);
    let j = equivocation_journal(&q);
    assert_eq!(j.len(), 192);
    assert_eq!(j[31], KIND_EQUIVOCATION);
    assert_eq!(&j[64..96], &pk(3));
    assert_eq!(aux_journal(&AuxInput::Equivocation(EquivocationWitness { a: st(&p1), b: st(&p2) })).unwrap(), j);

    // the same post re-sent with another fee op: same MsgId, not an equivocation
    let op = inscription_op(CHANNEL, &b1, parent, pk(3));
    let mut other_fee = fee();
    let last = other_fee.len() - 1;
    other_fee[last] ^= 1;
    let tx = tx_with(&RC3, &op, &other_fee);
    let resent = SignedTx { era: RC3, sig: sign_tx(3, &tx), tx };
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: resent }), Err(Error::SameMessage));
    // ...and across an era boundary (the same op under the 0.3.4 format)
    let tx = tx_with(&Era::V034, &op, &fee());
    let old = SignedTx { era: Era::V034, sig: sign_tx(3, &tx), tx };
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: old }), Err(Error::SameMessage));
    // two keys at one parent: no evidence (benign after a timeout or a reorg)
    let p3 = post(&RC3, CHANNEL, &b2, parent, 4);
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: st(&p3) }), Err(Error::NotSameSigner));
    // one key at two parents: no evidence
    let p4 = post(&RC3, CHANNEL, &b2, [0x43; 32], 3);
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: st(&p4) }), Err(Error::NotSameParent));
    // another channel
    let p5 = post(&RC3, [9; 32], &b2, parent, 3);
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: st(&p5) }), Err(Error::NotSameChannel));
    // a signature that does not verify
    let mut bad = st(&p2);
    bad.sig[5] ^= 1;
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: bad }), Err(Error::BadSignature { post: 1 }));
    // a post claiming another signer than the one who signed
    let op = inscription_op(CHANNEL, &b2, parent, pk(3));
    let tx = tx_with(&RC3, &op, &fee());
    let forged = SignedTx { era: RC3, sig: sign_tx(4, &tx), tx };
    assert_eq!(check_equivocation(&EquivocationWitness { a: st(&p1), b: forged }), Err(Error::BadSignature { post: 1 }));
}

#[test]
fn checkpoint_evidence_journal() {
    let c = c4();
    let (made, a, _) = run(&RC3, 900, &[1, 2, 3], [0x77; 32]);
    let w = witness(&c, RC3, &made, &[true, true, true]);
    let e = check_endorsement(&w, &a).unwrap();
    let j = aux_journal(&AuxInput::Checkpoint { witness: w, anchor: a }).unwrap();
    assert_eq!(j.len(), 640);
    assert_eq!(j[31], KIND_CHECKPOINT);
    assert_eq!(&j[32..], &update_tail(&e));
}
