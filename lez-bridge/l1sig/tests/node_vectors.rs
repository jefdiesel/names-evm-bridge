// SPDX-License-Identifier: MIT OR Apache-2.0
//! The node's own encoding fixtures (`testdata/node-op-vectors.json`, copied verbatim from
//! logos-blockchain `core/src/mantle/fixtures/ops/op_values.rs` at 0.3.5-rc.1 and 0.3.4): this crate's
//! readers decode them to the values the node built them from. The node's TRANSACTION-HASH vectors for
//! the forked format are printed only by an ignored node test (`mantle_test_vectors`); running it is in
//! RUN-AFTER-3AM.txt, so the fork-digest hash itself is checked here only against our own encoder.

mod common;
use common::*;
use l1sig_core::*;

#[test]
fn ed25519_keys_from_seeds_match_the_node() {
    // Ed25519Key::from_bytes(&[s; 32]).public_key() in the node's fixtures = RFC 8032 seed keys
    assert_eq!(hexs(&pk(0x11)), "d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c9778737");
    assert_eq!(hexs(&pk(0x12)), "204040e364c10f2bec9c1fe500a1cd4c247c89d650a01ed7e82caba867877c21");
    assert_eq!(hexs(&pk(0x22)), "a09aa5f47a6759802ff955f8dc2d2a14a5c99d23be97f864127ff9383455a4f0");
}

#[test]
fn inscription_vector_in_both_formats() {
    let op = node_vector("rc3", "INSCRIPTION_HEX");
    assert_eq!(op, node_vector("v034", "INSCRIPTION_HEX"), "the op encoding did not change between 0.3.4 and rc3");
    let payload = node_vector("rc3", "INSCRIPTION_PAYLOAD_HEX");
    assert_eq!(op[0], OP_INSCRIBE);
    assert_eq!(&op[1..], &payload[..]);
    for era in [Era::V034, RC3] {
        let mut tx = match era {
            Era::V034 => vec![],
            Era::Forked(d) => d.to_vec(),
        };
        tx.push(1);
        tx.extend_from_slice(&op);
        let ins = parse_post(&era, &tx).unwrap();
        assert_eq!(ins.channel, [0x20; 32]);
        assert_eq!(ins.payload, b"fixture");
        assert_eq!(ins.parent, [0x21; 32]);
        assert_eq!(ins.signer, pk(0x22));
        assert_eq!(ins.msg_id, blake2b256(&[&payload]), "MsgId = Blake2b-256 of the payload");
        assert_eq!(ins.tx_hash, blake2b256(&[b"MANTLE_TXHASH_V1", &tx]));
    }
    // the same bytes with the digest, read as 0.3.4, are not this op (the digest is pinned, never guessed)
    let mut tx = DIGEST.to_vec();
    tx.push(1);
    tx.extend_from_slice(&op);
    assert!(parse_post(&Era::V034, &tx).is_err());
    assert_eq!(parse_post(&Era::Forked([0x22; 32]), &tx), Err(Error::WrongEra));
}

#[test]
fn config_vector_in_both_formats() {
    for (set, ct) in [("rc3", 2u16), ("v034", 0x15u16)] {
        let op = node_vector(set, "CHANNEL_CONFIG_HEX");
        assert_eq!(op[0], OP_CONFIG);
        let mut tx = DIGEST.to_vec();
        tx.push(1);
        tx.extend_from_slice(&op);
        let c = parse_config(&RC3, &tx).unwrap();
        assert_eq!(c.channel, [0x10; 32]);
        assert_eq!(c.parent, [0; 32]);
        assert_eq!(c.keys, vec![pk(0x11), pk(0x12)]);
        assert_eq!((c.posting_timeframe, c.posting_timeout), (0x13, 0x14));
        assert_eq!((c.configuration_threshold, c.transfer_threshold), (ct, 0x16));
        assert_eq!(c.id, blake2b256(&[&op[1..]]));
    }
    assert_eq!(&node_vector("rc3", "CHANNEL_CONFIG_HEX")[1..], &node_vector("rc3", "CHANNEL_CONFIG_PAYLOAD_HEX")[..]);
}

#[test]
fn transfer_first_is_not_a_post() {
    // TRANSFER_AND_INSCRIPTION_COLUMN_HEX: count 2, transfer, inscription. The sequencer puts its
    // inscription first; a transaction that does not is refused (no other op is parsed).
    let mut tx = DIGEST.to_vec();
    tx.extend_from_slice(&node_vector("rc3", "TRANSFER_AND_INSCRIPTION_COLUMN_HEX"));
    assert_eq!(parse_post(&RC3, &tx), Err(Error::FirstOp { want: OP_INSCRIBE, got: Some(0) }));
    assert_eq!(parse_post(&RC3, &DIGEST), Err(Error::FirstOp { want: OP_INSCRIBE, got: None }));
    let mut zero = DIGEST.to_vec();
    zero.extend_from_slice(&[0, OP_INSCRIBE]);
    assert_eq!(parse_post(&RC3, &zero), Err(Error::FirstOp { want: OP_INSCRIBE, got: None }), "op count 0");
}

#[test]
fn truncated_ops_refused() {
    let op = node_vector("rc3", "INSCRIPTION_HEX");
    let mut tx = DIGEST.to_vec();
    tx.push(1);
    tx.extend_from_slice(&op[..op.len() - 1]);
    assert_eq!(parse_post(&RC3, &tx), Err(Error::Truncated));
    // a length prefix pointing past the end (u32::MAX)
    let mut tx = DIGEST.to_vec();
    tx.push(1);
    tx.extend_from_slice(&op[..33]);
    tx.extend_from_slice(&[0xff; 4]);
    assert_eq!(parse_post(&RC3, &tx), Err(Error::Truncated));
    let cfg = node_vector("rc3", "CHANNEL_CONFIG_HEX");
    let mut tx = DIGEST.to_vec();
    tx.push(1);
    tx.extend_from_slice(&cfg[..cfg.len() - 2]);
    assert_eq!(parse_config(&RC3, &tx), Err(Error::Truncated));
}
