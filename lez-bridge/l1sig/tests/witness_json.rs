// SPDX-License-Identifier: MIT OR Apache-2.0
//! The witness files `tools/l1sig-fetch.py` wrote (`tools/test_l1sig_fetch.py --write-vectors`): Python
//! (an independent implementation) writes them, this crate reads and checks them. Feature `cli`.
#![cfg(feature = "cli")]

mod common;
use common::*;
use l1sig_core::json::{Parsed, parse};
use l1sig_core::*;

fn load(name: &str) -> Parsed {
    parse(&json(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn real_run_with_a_hypothetical_threshold_of_two() {
    let Parsed::Aux(AuxInput::Checkpoint { witness, anchor }) = load("witness-real-hyp-t2.json") else { panic!("kind") };
    assert_eq!(witness.era, Era::V034);
    assert_eq!(anchor.block_id, 83047);
    let e = check_endorsement(&witness, &anchor).unwrap();
    assert_eq!(e.signer_bitmap, 0b0101);
    assert_eq!((e.extended, e.skipped), (6, 0));
    let j = aux_journal(&AuxInput::Checkpoint { witness, anchor }).unwrap();
    assert_eq!(j.len(), 640);
}

#[test]
fn real_run_with_the_channels_threshold_is_refused() {
    let Parsed::Update(w, a) = load("witness-real-t3.json") else { panic!("kind") };
    assert_eq!(w.committee.threshold, 3);
    assert_eq!(check_endorsement(&w, &a), Err(Error::BelowThreshold { signers: 2, threshold: 3 }));
}

#[test]
fn synthetic_aux_witnesses() {
    let Parsed::Aux(eq @ AuxInput::Equivocation(_)) = load("witness-synth-equivocation.json") else { panic!("kind") };
    let j = aux_journal(&eq).unwrap();
    assert_eq!(j[31], KIND_EQUIVOCATION);
    assert_eq!(&j[64..96], &pk(3));
    let Parsed::Aux(rot @ AuxInput::Rotation(_)) = load("witness-synth-rotation.json") else { panic!("kind") };
    let AuxInput::Rotation(w) = &rot else { unreachable!() };
    let r = check_rotation(w).unwrap();
    assert_eq!(r.signer_bitmap, 0b1011);
    assert_eq!(r.new.keys, vec![pk(2), pk(5), pk(6)]);
    assert_eq!(r.new.threshold, 2);
    let Parsed::Aux(AuxInput::Checkpoint { witness, anchor }) = load("witness-synth-size.json") else { panic!("kind") };
    let e = check_endorsement(&witness, &anchor).unwrap();
    assert_eq!(e.signers(), 3);
    assert_eq!(e.era, DIGEST);
}

#[test]
fn real_run3_with_a_prefix_meets_the_real_threshold() {
    let Parsed::Aux(AuxInput::Checkpoint { witness, anchor }) = load("witness-real-run3-t3.json") else { panic!("kind") };
    assert_eq!(witness.committee.threshold, 3, "the channel's real threshold");
    let e = check_endorsement(&witness, &anchor).unwrap();
    assert_eq!(e.signer_bitmap, 0b0111);
    assert_eq!(e.start.tip.block_id, 82908);
    let Parsed::Aux(p @ AuxInput::Post(_)) = load("witness-synth-post.json") else { panic!("kind") };
    assert_eq!(aux_journal(&p).unwrap()[31], KIND_POST);
}

#[test]
fn malformed_json_is_an_error_not_a_panic() {
    let mut v = json("witness-real-t3.json");
    v["kind"] = serde_json::json!("nonsense");
    assert!(parse(&v).is_err());
    let mut v = json("witness-real-t3.json");
    v["posts"][0]["tx"] = serde_json::json!("abc");
    assert!(parse(&v).is_err());
    let mut v = json("witness-real-t3.json");
    v["committee"]["threshold"] = serde_json::json!(70000);
    assert!(parse(&v).is_err());
}

/// The journals pinned in `testdata/journal-vectors.json`, which `vault/test/L1SigGateVector.t.sol` feeds to
/// the gate byte for byte.
#[test]
fn journals_equal_the_gate_vectors() {
    let v = json("journal-vectors.json");
    for k in ["rotation", "equivocation", "checkpoint", "checkpoint_real", "post", "checkpoint_run3"] {
        let Parsed::Aux(input) = load(v[k]["witness"].as_str().unwrap()) else { panic!("{k}: kind") };
        assert_eq!(hexs(&aux_journal(&input).unwrap()), v[k]["journal"].as_str().unwrap(), "{k}");
    }
}

