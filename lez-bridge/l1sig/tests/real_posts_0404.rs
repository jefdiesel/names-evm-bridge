// SPDX-License-Identifier: MIT OR Apache-2.0
//! Real channel 0404...04 posts and checkpoint witness from the public Logos testnet (LEZ v0.4.1,
//! node 0.4.x `Era::Forked` format, read 2026-12-20, read-only):
//! - `testdata/node-answers-0404/channel.json` (5 accredited keys, configuration_threshold 4)
//! - `testdata/node-answers-0404/chain-fork.json` (fork digest `c0ec...bbf`)
//! - `testdata/testnet-0404-posts.json` (278 posts, LEZ blocks 24086-24363)
//! - `testdata/witness-real-0404-t4.json` (real 4-of-5 checkpoint witness, anchor LEZ 24283, 15 posts)

mod common;
use common::*;
use l1sig_core::*;

const CHANNEL_0404: [u8; 32] = [0x04; 32];
const FORK_DIGEST_HEX: &str = "c0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf";

struct Real0404 {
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

fn fork_digest_0404() -> [u8; 32] {
    let d = json("node-answers-0404/chain-fork.json");
    let hex_str = d["fork_digest"].as_str().unwrap();
    assert_eq!(hex_str, FORK_DIGEST_HEX);
    h32(hex_str)
}

fn channel_0404_committee() -> Committee {
    let ch = json("node-answers-0404/channel.json");
    let keys: Vec<[u8; 32]> = ch["accredited_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| h32(k.as_str().unwrap()))
        .collect();
    Committee {
        channel: CHANNEL_0404,
        config_id: h32(ch["config_tip_hash"].as_str().unwrap()),
        threshold: ch["configuration_threshold"].as_u64().unwrap() as u16,
        keys,
    }
}

fn posts_0404() -> (Committee, Era, Vec<Real0404>) {
    let d = json("testnet-0404-posts.json");
    let digest = fork_digest_0404();
    assert_eq!(h32(d["channel"].as_str().unwrap()), CHANNEL_0404);
    assert_eq!(h32(d["era"].as_str().unwrap()), digest);
    let keys: Vec<[u8; 32]> = d["committee"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| h32(k.as_str().unwrap()))
        .collect();
    let c = Committee {
        channel: CHANNEL_0404,
        config_id: h32(d["committee"]["config_tip"].as_str().unwrap()),
        threshold: d["committee"]["configuration_threshold"].as_u64().unwrap() as u16,
        keys,
    };
    let posts = d["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let s = |k: &str| p[k].as_str().unwrap().to_string();
            Real0404 {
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
    (c, Era::Forked(digest), posts)
}

fn load_witness_0404() -> (EndorseWitness, Anchor) {
    let v = json("witness-real-0404-t4.json");
    assert_eq!(v["kind"].as_str().unwrap(), "checkpoint");
    let era = Era::Forked(h32(v["era"].as_str().unwrap()));
    let committee = Committee {
        channel: h32(v["committee"]["channel"].as_str().unwrap()),
        config_id: h32(v["committee"]["config_id"].as_str().unwrap()),
        threshold: v["committee"]["threshold"].as_u64().unwrap() as u16,
        keys: v["committee"]["keys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| h32(k.as_str().unwrap()))
            .collect(),
    };
    let anchor = Anchor {
        block_id: v["anchor"]["block_id"].as_u64().unwrap(),
        block_hash: h32(v["anchor"]["block_hash"].as_str().unwrap()),
    };
    let start = Start {
        parent: h32(v["start"]["parent"].as_str().unwrap()),
        tip: Anchor {
            block_id: v["start"]["tip"]["block_id"].as_u64().unwrap(),
            block_hash: h32(v["start"]["tip"]["block_hash"].as_str().unwrap()),
        },
    };
    let posts = v["posts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| Post {
            tx: hex(p["tx"].as_str().unwrap()),
            sig: p["sig"].as_str().map(h64),
            switch: p.get("switch").and_then(|x| x.as_bool()).unwrap_or(false),
        })
        .collect();
    let witness = EndorseWitness { committee, era, next_era: None, start, posts };
    #[cfg(feature = "cli")]
    {
        let parsed = l1sig_core::json::parse(&v).expect("l1sig_core::json::parse");
        let l1sig_core::json::Parsed::Aux(AuxInput::Checkpoint { witness: pw, anchor: pa }) = parsed else {
            panic!("expected checkpoint witness");
        };
        assert_eq!(pw, witness);
        assert_eq!(pa, anchor);
    }
    (witness, anchor)
}

#[test]
fn channel_0404_committee_passes_check_at_threshold_4() {
    let ch_c = channel_0404_committee();
    assert_eq!(ch_c.keys.len(), 5);
    assert_eq!(ch_c.threshold, 4);
    ch_c.check().unwrap();
    let (posts_c, _, _) = posts_0404();
    assert_eq!(posts_c, ch_c, "testnet-0404-posts.json committee matches channel.json");
}

#[test]
fn every_real_0404_post_verifies_in_forked_era() {
    let (c, era, posts) = posts_0404();
    assert_eq!(posts.len(), 278);
    assert_eq!(posts.first().unwrap().lez_id, 24086);
    assert_eq!(posts.last().unwrap().lez_id, 24363);

    let mut per_key = [0usize; 5];
    for r in &posts {
        let ins = parse_post(&era, &r.tx).unwrap();
        assert_eq!(ins.tx_hash, r.tx_hash, "LEZ {}: tx hash recomputed = node's", r.lez_id);
        assert_eq!(ins.channel, c.channel, "LEZ {}: channel", r.lez_id);
        assert_eq!(ins.signer, r.signer, "LEZ {}: signer", r.lez_id);
        assert_eq!(ins.parent, r.parent, "LEZ {}: parent", r.lez_id);
        assert_eq!(ins.msg_id, r.msg_id, "LEZ {}: msg_id", r.lez_id);
        assert_eq!(c.index_of(&ins.signer), Some(r.signer_index), "LEZ {}: signer index", r.lez_id);
        assert!(verify(&ins.signer, &ins.tx_hash, &r.sig), "LEZ {}: Ed25519 signature", r.lez_id);
        let h = lez_header(ins.payload).unwrap();
        assert!(h.hash_ok, "LEZ {}: LEZ block hash recomputes", r.lez_id);
        assert_eq!((h.block_id, h.hash, h.prev), (r.lez_id, r.lez_hash, r.lez_prev), "LEZ {}: header", r.lez_id);
        per_key[r.signer_index] += 1;
    }

    // Four accredited keys posted; key 1 (431e4ff1...) posted none in this window.
    assert!(hexs(&c.keys[1]).starts_with("431e4ff1"));
    assert_eq!(per_key[1], 0);
    for idx in [0, 2, 3, 4] {
        assert!(per_key[idx] > 0, "key index {idx} should have posted");
    }
}

#[test]
fn real_0404_t4_witness_passes_and_refuses_dropped_sig_or_wrong_era() {
    let (w, anchor) = load_witness_0404();
    let digest = fork_digest_0404();
    assert_eq!(w.era, Era::Forked(digest));
    assert_eq!(w.committee, channel_0404_committee());
    assert_eq!(w.committee.threshold, 4);
    assert_eq!(anchor.block_id, 24283);
    assert_eq!(w.posts.len(), 15);

    // Passes at threshold 4.
    let e = check_endorsement(&w, &anchor).unwrap();
    assert_eq!(e.signers(), 4);
    assert_eq!(e.signer_bitmap, 0b11101, "keys 0, 2, 3, 4 signed; key 1 silent");
    assert_eq!(e.era, digest);
    assert_eq!(e.last_era, digest);
    assert_eq!(e.extended, 15);
    assert_eq!(e.skipped, 0);
    let j = aux_journal(&AuxInput::Checkpoint { witness: w.clone(), anchor }).unwrap();
    assert_eq!(j.len(), 640);
    assert_eq!(j[31], KIND_CHECKPOINT);

    // Dropping any one of the 4 signatures is refused at threshold 4.
    let signed_positions: Vec<usize> = w
        .posts
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.sig.is_some().then_some(i))
        .collect();
    assert_eq!(signed_positions.len(), 4);
    for &pos in &signed_positions {
        let mut dropped = w.clone();
        dropped.posts[pos].sig = None;
        let err = check_endorsement(&dropped, &anchor).unwrap_err();
        if pos == w.posts.len() - 1 {
            assert_eq!(err, Error::UnsignedLast, "dropping last sig at pos {pos}");
            // Even if truncated to the previous signed post, 3 < 4 is still refused.
            let prev_signed = signed_positions[signed_positions.len() - 2];
            dropped.posts.truncate(prev_signed + 1);
            assert_eq!(
                check_endorsement(&dropped, &anchor),
                Err(Error::BelowThreshold { signers: 3, threshold: 4 }),
                "truncated after dropping last sig"
            );
        } else {
            assert_eq!(
                err,
                Error::BelowThreshold { signers: 3, threshold: 4 },
                "dropping sig at pos {pos}"
            );
        }
    }

    // Wrong era: wrong fork digest is refused.
    let mut bad_digest = digest;
    bad_digest[0] ^= 1;
    let mut wrong_fork = w.clone();
    wrong_fork.era = Era::Forked(bad_digest);
    assert_eq!(check_endorsement(&wrong_fork, &anchor), Err(Error::WrongEra));

    // Wrong era: Era::V034 (no fork digest) is refused.
    let mut wrong_v034 = w.clone();
    wrong_v034.era = Era::V034;
    assert!(check_endorsement(&wrong_v034, &anchor).is_err());
}
