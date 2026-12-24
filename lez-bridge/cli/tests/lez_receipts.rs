// SPDX-License-Identifier: MIT OR Apache-2.0
//! The CLI's risc0 is the one the LEZ sequencer of its release (v0.4.0 or v0.4.1) verifies with.
//!
//! The CLI makes the privacy receipts of private claims and burns; the sequencer accepts a
//! succinct receipt only if its recursion program is under the sequencer's control root. LEZ v0.4.0
//! and v0.4.1 link risc0-circuit-recursion 4.1.0 (`ALLOWED_CONTROL_ROOT = e6feef13…551d`), matching the
//! outbound provers and the 3.1.0 Sepolia Groth16 verifier (`VERSIONS.toml`).

use common::{block::Block, transaction::LeeTransaction};
use risc0_zkvm::{InnerReceipt, VerifierContext};

/// risc0-circuit-recursion 4.1.0 `ALLOWED_CONTROL_ROOT` (LEZ v0.4.0's and v0.4.1's; `VERSIONS.toml`).
const LEZ_V040_CONTROL_ROOT: &str = "e6feef13db7aed4a731c7b0852de1f5c89b137726073f625d05333184d3a551d";
/// LEZ v0.4.0's `lee::PRIVACY_PRESERVING_CIRCUIT_ID` (tag v0.4.0, a255b42; the image id of its
/// checked-in `artifacts/lee/privacy_preserving_circuit`): the fixture block's receipt proves it.
/// v0.4.1 has a new circuit (PR #1165), so a v0.4.1 sequencer refuses this receipt.
const LEZ_V040_PRIVACY_CIRCUIT_ID: &str = "1fb2b4f9c3ece52a52f79a0561eca46dcf8e4fa6f62c168764500a27d73a5577";

/// The protocol table's circuit id for the LEZ release this build links (`networks/lez-protocols.json`).
fn table_circuit(protocol: &str) -> String {
    let t: serde_json::Value = serde_json::from_str(include_str!("../../../networks/lez-protocols.json")).unwrap();
    t["protocols"][protocol]["privacy_circuit_id"].as_str().unwrap().to_owned()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 64 hex digits as 32 bytes (risc0's `Digest` has no `FromStr`).
fn unhex32(s: &str) -> [u8; 32] {
    assert_eq!(s.len(), 64, "{s}");
    std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex"))
}

/// Each private transaction's receipt and the journal it proves (`to_borsh_frame(context, execution)`).
fn private_receipts(block: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let block: Block = borsh::from_slice(block).expect("a v0.4.0 block");
    block
        .body
        .transactions
        .iter()
        .filter_map(|tx| match tx {
            LeeTransaction::PrivacyPreserving(tx) => {
                let m = tx.message();
                Some((tx.witness_set().proof().clone().into_inner(), lee_core::to_borsh_frame(&(&m.public_context, &m.execution))))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn the_cli_links_its_lez_releases_recursion_circuit() {
    let protocol = env!("LEZ_PROTOCOL"); // build.rs: the tag of the LEZ dependencies
    let root = risc0_circuit_recursion::control_id::ALLOWED_CONTROL_ROOT;
    assert_eq!(hex(root.as_bytes()), LEZ_V040_CONTROL_ROOT, "risc0-circuit-recursion is not LEZ {protocol}'s (4.1.0)");
    let id = risc0_zkvm::sha::Digest::from(lee::PRIVACY_PRESERVING_CIRCUIT_ID);
    assert_eq!(hex(id.as_bytes()), table_circuit(protocol), "the privacy circuit is not LEZ {protocol}'s");
    assert_eq!(table_circuit("v0.4.0"), LEZ_V040_PRIVACY_CIRCUIT_ID);
}

/// The private claim of the v0.4.0 fixture run (`public-demo/v040/record-fixtures.sh`, block 137;
/// the same block as `outbound/fixtures/v040/block-137.bin`), which that chain's sequencer accepted.
#[test]
fn a_privacy_receipt_the_v040_sequencer_accepted_verifies_here() {
    let raw = include_bytes!("fixtures/v040-private-claim-block-137.bin");
    let receipts = private_receipts(raw);
    assert_eq!(receipts.len(), 1, "fixture block holds one private transaction");
    let (proof, journal) = &receipts[0];
    let inner: InnerReceipt = borsh::from_slice(proof).expect("an InnerReceipt");
    let InnerReceipt::Succinct(succinct) = &inner else { panic!("LEZ v0.4.0 makes succinct receipts") };
    // the receipt proves LEZ v0.4.0's privacy circuit over the transaction's journal (its claim is
    // pruned on the wire, so it is checked by digest, as the sequencer does)
    // (from the hex, not `lee::PRIVACY_PRESERVING_CIRCUIT_ID`: a v0.4.1 build links v0.4.1's circuit)
    let circuit = risc0_zkvm::sha::Digest::from_bytes(unhex32(LEZ_V040_PRIVACY_CIRCUIT_ID));
    assert_eq!(hex(circuit.as_bytes()), LEZ_V040_PRIVACY_CIRCUIT_ID);
    risc0_zkvm::Receipt::new(inner.clone(), journal.clone())
        .verify(circuit)
        .unwrap_or_else(|e| panic!("refused under LEZ v0.4.0's circuit by this build's verifier (control id {}): {e}", hex(succinct.control_id.as_bytes())));
    let ctx = VerifierContext::default();
    inner
        .verify_integrity_with_context(&ctx)
        .unwrap_or_else(|e| panic!("refused by this build's verifier (control id {}): {e}", hex(succinct.control_id.as_bytes())));
    let mut bad = succinct.clone();
    let mid = bad.seal.len() / 2;
    bad.seal[mid] ^= 1;
    assert!(InnerReceipt::Succinct(bad).verify_integrity_with_context(&ctx).is_err());
}
