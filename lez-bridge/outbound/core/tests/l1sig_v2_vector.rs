// SPDX-License-Identifier: MIT OR Apache-2.0
//! Generator and freshness test for `vault/test/fixtures/L1SigV2Vector.sol`.
//!
//! Every V2 (and V1 comparison) update journal fed to `L1SigGate` + merged `BridgeVault` in
//! `vault/test/L1SigGateWindDown.t.sol` is encoded here by Rust's
//! `outbound_core::journal::UpdateJournal::abi_encode` — never hand-assembled in Solidity.
//!
//! To regenerate `vault/test/fixtures/L1SigV2Vector.sol`:
//!   cargo test -p outbound_core --features trusted-tip,journal-v2 --test l1sig_v2_vector -- --ignored

use bridge_core::{EthAddress, GLOBAL, cfg_id};
use lee_core::account::AccountId;
use outbound_core::{
    journal::{JournalVersion, UpdateJournal},
    view::{ClaimDelta, Exit},
};
use std::path::{Path, PathBuf};

const EVM_CHAIN_ID: u64 = 31337;
const VAULT: EthAddress = [0x11; 20];
const USDC: EthAddress = [0xAA; 20];
const CHANNEL_ID: [u8; 32] = [0x04; 32];
const ZONE_ID: [u8; 32] = [0x22; 32];
const PROGRAM_ID: [u8; 32] = [0x33; 32];

const STATE_0: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00,
];
const STATE_1: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01,
];
const STATE_2_V1: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02,
];
const STATE_2_NO_STOP: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x03,
];
const STATE_3_FINAL: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x04,
];
const STATE_4_DROP_GLOBAL: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x05,
];
const STATE_4_LATE_CLAIM: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x06,
];
const STATE_4_HONEST_EXIT: [u8; 32] = [
    0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x07,
];
const CLAIM_ACC_1: [u8; 32] = [0xA1; 32];
const EXIT_COMMITMENT: [u8; 32] = [0xE7; 32];
const MINT_STOPPED_BLOCK: u64 = 500;

fn hex_str(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_words(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (i, chunk) in bytes.chunks(32).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str("        hex\"");
        out.push_str(&hex_str(chunk));
        out.push('"');
    }
    out
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../vault/test/fixtures/L1SigV2Vector.sol")
}

fn render_fixture() -> String {
    let cfg = cfg_id(EVM_CHAIN_ID, &VAULT, &CHANNEL_ID, &ZONE_ID, &AccountId::new(PROGRAM_ID));

    // 1. V2 update before windDown: claims 1 x USDC denom 0, advances STATE_0 -> STATE_1.
    let j_v2_advance = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_0,
        new_state: STATE_1,
        deposit_roots_used: vec![],
        claims: vec![ClaimDelta { token: USDC, denom_index: 0, count: 1 }],
        exits: vec![],
        claim_acc_root: CLAIM_ACC_1,
        claim_acc_count: 1,
        wound_down: vec![],
        mint_stopped_block: 0,
    };

    // 2. V2 update reporting GLOBAL before vault windDown(): must be refused (NotWoundDown).
    let j_v2_early_stop = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_0,
        new_state: STATE_1,
        deposit_roots_used: vec![],
        claims: vec![],
        exits: vec![],
        claim_acc_root: [0; 32],
        claim_acc_count: 0,
        wound_down: vec![GLOBAL],
        mint_stopped_block: MINT_STOPPED_BLOCK,
    };

    // 3. V1 journal after windDown(): advances STATE_1 -> STATE_2_V1 but NEVER fixes finalState.
    let j_v1_after_winddown = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_1,
        new_state: STATE_2_V1,
        deposit_roots_used: vec![],
        claims: vec![],
        exits: vec![],
        claim_acc_root: [0; 32],
        claim_acc_count: 0,
        wound_down: vec![],
        mint_stopped_block: 0,
    };

    // 4. V2 journal after windDown() without GLOBAL (mint_stopped_block set alone means nothing):
    //    advances STATE_2_V1 -> STATE_2_NO_STOP, does not fix finalState.
    let j_v2_no_stop = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_2_V1,
        new_state: STATE_2_NO_STOP,
        deposit_roots_used: vec![],
        claims: vec![],
        exits: vec![],
        claim_acc_root: CLAIM_ACC_1,
        claim_acc_count: 1,
        wound_down: vec![],
        mint_stopped_block: MINT_STOPPED_BLOCK,
    };

    // 5. V2 journal after windDown() holding GLOBAL + mint_stopped_block = 500:
    //    advances STATE_2_NO_STOP -> STATE_3_FINAL and fixes finalState + mintStoppedBlock.
    let j_v2_stop = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_2_NO_STOP,
        new_state: STATE_3_FINAL,
        deposit_roots_used: vec![],
        claims: vec![],
        exits: vec![],
        claim_acc_root: CLAIM_ACC_1,
        claim_acc_count: 1,
        wound_down: vec![GLOBAL],
        mint_stopped_block: MINT_STOPPED_BLOCK,
    };

    // 6. V2 journal after finalState dropping GLOBAL: refused (MintNotStopped).
    let j_v2_drop_global = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_3_FINAL,
        new_state: STATE_4_DROP_GLOBAL,
        deposit_roots_used: vec![],
        claims: vec![],
        exits: vec![],
        claim_acc_root: CLAIM_ACC_1,
        claim_acc_count: 1,
        wound_down: vec![],
        mint_stopped_block: 0,
    };

    // 7. V2 journal after finalState carrying a late claim: refused (ClaimsAfterMintStop).
    let j_v2_late_claim = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_3_FINAL,
        new_state: STATE_4_LATE_CLAIM,
        deposit_roots_used: vec![],
        claims: vec![ClaimDelta { token: USDC, denom_index: 0, count: 1 }],
        exits: vec![],
        claim_acc_root: CLAIM_ACC_1,
        claim_acc_count: 2,
        wound_down: vec![GLOBAL],
        mint_stopped_block: 0,
    };

    // 8. V2 journal after finalState keeping GLOBAL with a backed exit (no claims):
    //    succeeds, advances g2State to STATE_4_HONEST_EXIT, leaves finalState and mintStoppedBlock fixed.
    let j_v2_honest_exit = UpdateJournal {
        cfg_id: cfg,
        prev_state: STATE_3_FINAL,
        new_state: STATE_4_HONEST_EXIT,
        deposit_roots_used: vec![],
        claims: vec![],
        exits: vec![Exit { token: USDC, denom_index: 0, commitment: EXIT_COMMITMENT }],
        claim_acc_root: CLAIM_ACC_1,
        claim_acc_count: 1,
        wound_down: vec![GLOBAL],
        mint_stopped_block: 0,
    };

    let b_v2_advance = j_v2_advance.abi_encode(JournalVersion::V2);
    let b_v2_early_stop = j_v2_early_stop.abi_encode(JournalVersion::V2);
    let b_v1_after_winddown = j_v1_after_winddown.abi_encode(JournalVersion::V1);
    let b_v2_no_stop = j_v2_no_stop.abi_encode(JournalVersion::V2);
    let b_v2_stop = j_v2_stop.abi_encode(JournalVersion::V2);
    let b_v2_drop_global = j_v2_drop_global.abi_encode(JournalVersion::V2);
    let b_v2_late_claim = j_v2_late_claim.abi_encode(JournalVersion::V2);
    let b_v2_honest_exit = j_v2_honest_exit.abi_encode(JournalVersion::V2);

    // Sanity round-trip on every encoded journal.
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_advance), Some(j_v2_advance));
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_early_stop), Some(j_v2_early_stop));
    assert_eq!(UpdateJournal::abi_decode_v1(&b_v1_after_winddown), Some(j_v1_after_winddown));
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_no_stop), Some(j_v2_no_stop));
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_stop), Some(j_v2_stop));
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_drop_global), Some(j_v2_drop_global));
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_late_claim), Some(j_v2_late_claim));
    assert_eq!(UpdateJournal::abi_decode_v2(&b_v2_honest_exit), Some(j_v2_honest_exit));

    format!(
        "// SPDX-License-Identifier: MIT OR Apache-2.0\n\
         // GENERATED by `cargo test -p outbound_core --features trusted-tip,journal-v2 --test l1sig_v2_vector -- --ignored`\n\
         // (lez-bridge/outbound/core/tests/l1sig_v2_vector.rs) via `outbound_core::journal::UpdateJournal::abi_encode`. Do not edit.\n\
         pragma solidity ^0.8.28;\n\
         \n\
         library L1SigV2Vector {{\n\
         \x20   uint256 constant EVM_CHAIN_ID = {EVM_CHAIN_ID};\n\
         \x20   address constant VAULT = 0x1111111111111111111111111111111111111111;\n\
         \x20   address constant USDC = 0xaAaAaAaaAaAaAaaAaAAAAAAAAaaaAaAaAaaAaaAa;\n\
         \x20   bytes32 constant CHANNEL_ID = 0x{channel};\n\
         \x20   bytes32 constant ZONE_ID = 0x{zone};\n\
         \x20   bytes32 constant PROGRAM_ID = 0x{program};\n\
         \x20   bytes32 constant CFG_ID = 0x{cfg};\n\
         \x20   bytes32 constant STATE_0 = 0x{s0};\n\
         \x20   bytes32 constant STATE_1 = 0x{s1};\n\
         \x20   bytes32 constant STATE_2_V1 = 0x{s2v1};\n\
         \x20   bytes32 constant STATE_2_NO_STOP = 0x{s2ns};\n\
         \x20   bytes32 constant STATE_3_FINAL = 0x{s3};\n\
         \x20   bytes32 constant STATE_4_DROP_GLOBAL = 0x{s4dg};\n\
         \x20   bytes32 constant STATE_4_LATE_CLAIM = 0x{s4lc};\n\
         \x20   bytes32 constant STATE_4_HONEST_EXIT = 0x{s4he};\n\
         \x20   bytes32 constant EXIT_COMMITMENT = 0x{exit_c};\n\
         \x20   uint64 constant MINT_STOPPED_BLOCK = {MINT_STOPPED_BLOCK};\n\
         \n\
         \x20   bytes constant JOURNAL_V2_ADVANCE =\n{j1};\n\
         \x20   bytes constant JOURNAL_V2_EARLY_STOP =\n{j2};\n\
         \x20   bytes constant JOURNAL_V1_AFTER_WINDDOWN =\n{j3};\n\
         \x20   bytes constant JOURNAL_V2_NO_STOP =\n{j4};\n\
         \x20   bytes constant JOURNAL_V2_STOP =\n{j5};\n\
         \x20   bytes constant JOURNAL_V2_DROP_GLOBAL =\n{j6};\n\
         \x20   bytes constant JOURNAL_V2_LATE_CLAIM =\n{j7};\n\
         \x20   bytes constant JOURNAL_V2_HONEST_EXIT =\n{j8};\n\
         }}\n",
        channel = hex_str(&CHANNEL_ID),
        zone = hex_str(&ZONE_ID),
        program = hex_str(&PROGRAM_ID),
        cfg = hex_str(&cfg),
        s0 = hex_str(&STATE_0),
        s1 = hex_str(&STATE_1),
        s2v1 = hex_str(&STATE_2_V1),
        s2ns = hex_str(&STATE_2_NO_STOP),
        s3 = hex_str(&STATE_3_FINAL),
        s4dg = hex_str(&STATE_4_DROP_GLOBAL),
        s4lc = hex_str(&STATE_4_LATE_CLAIM),
        s4he = hex_str(&STATE_4_HONEST_EXIT),
        exit_c = hex_str(&EXIT_COMMITMENT),
        j1 = hex_words(&b_v2_advance),
        j2 = hex_words(&b_v2_early_stop),
        j3 = hex_words(&b_v1_after_winddown),
        j4 = hex_words(&b_v2_no_stop),
        j5 = hex_words(&b_v2_stop),
        j6 = hex_words(&b_v2_drop_global),
        j7 = hex_words(&b_v2_late_claim),
        j8 = hex_words(&b_v2_honest_exit),
    )
}

#[test]
#[ignore]
fn generate_l1sig_v2_vector_sol() {
    let path = fixture_path();
    std::fs::write(&path, render_fixture()).expect("write L1SigV2Vector.sol");
}

#[test]
fn l1sig_v2_vector_sol_is_up_to_date() {
    let path = fixture_path();
    let want = render_fixture();
    let got = std::fs::read_to_string(&path).unwrap_or_default();
    if got != want {
        panic!(
            "{} is missing or stale; regenerate with:\n  cargo test -p outbound_core --features trusted-tip,journal-v2 --test l1sig_v2_vector -- --ignored\n--- BEGIN EXPECTED ---\n{want}--- END EXPECTED ---",
            path.display()
        );
    }
}
