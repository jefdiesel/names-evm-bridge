//! G2-lite tests. Natively and in RISC Zero's EXECUTOR only (no proving anywhere). Run on the test machine:
//!   cd lez-bridge/outbound && cargo test --release -j 4 -- --nocapture
//!
//! Fixtures (`outbound/fixtures/`) are real blocks of local LEZ sequencers:
//! - `v040/`: LEZ v0.4.0 (a255b42, standalone), recorded by `public-demo/v040/record-fixtures.sh`
//!   (`lez-bridge/scripts/e2e-security.sh fixed`, then a shield, a private claim and a private
//!   burn) on a throwaway chain with an anvil vault, fresh keys, the bridge and token programs as
//!   they are since the 2026-11-14 security fixes. Blocks 20..42, 86, 137, 182 (see `V4_*` below).
//!   The private transactions carry privacy-circuit receipts made with risc0 3.1.0 under LEZ
//!   v0.4.0's circuit, so the guests verify them as assumptions.
//! - `private/rc1-receipt-<id>.{journal,proof}`: the privacy receipts (journal frame and borsh
//!   `InnerReceipt`) of the LEZ v0.4.0-rc1 blocks `private/block-<id>.bin`, made with risc0 3.0.x,
//!   cut out with the pre-v0.4.0 parser (`wire.rs` at 2f093af): the 3.1 verifier must refuse them.
//! - `public9/`, `rc3/`, `secfix/`, `private/block-*.bin`: the pre-v0.4.0 blocks (rc1 and rc3 wire
//!   format, which v0.4.0 changed: receipts, witness entries, the fee's place), kept for the
//!   record. Only the RFP-021 attested private claim (`private/block-4998.bin`) has no v0.4.0
//!   counterpart yet: the tests that read it fail until one is recorded.

use borsh::BorshDeserialize as _;
use bridge_core::{claim_nullifier, nullifier_address};
use lee_core::{RootCall, account::{AccountId, Actor}};
use outbound_core::{
    G2Error,
    finality::{BlockRef, KIND_LOGOS_LIGHT_CLIENT, KIND_TRUSTED_TIP, TrustedTip},
    journal::{JournalVersion, UpdateJournal},
    state::G2State,
    update::{AcceptAll, GuestHeader, HostAcc, NoMeter, UpdateInput, update},
    view::{At, BatchOut, BridgeView, ClaimDelta, Exit, Extractor, TokenView},
    wire,
};
use outbound_host::*;
use std::path::PathBuf;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures")
}

fn block(dir: &str, id: u64) -> Vec<u8> {
    std::fs::read(fixtures().join(dir).join(format!("block-{id}.bin"))).unwrap_or_else(|e| panic!("fixture {dir}/{id}: {e}"))
}

fn acct(s: &str) -> [u8; 32] {
    parse_account(s).unwrap()
}

fn h32(s: &str) -> [u8; 32] {
    parse_hex::<32>(s).unwrap()
}

fn h20(s: &str) -> [u8; 20] {
    parse_hex::<20>(s).unwrap()
}

// v040 (public-demo/v040/record-fixtures.sh, ids from its run/ids.env, copied to fixtures/v040/ids.env, and the CLI's output):
// a stranger's Initialize reverted 20, the retired Init reverted 21, Initialize 22, a second one
// reverted 23, register 24, the sponsor over the cap reverted 25 and at the cap 26, a fee transfer
// 27, the header key's Mint, SetAuthority and renounce reverted 28-30, a control definition of the
// token program (not the bridge's) 31-33, AttestRoot 34, the attacker's claim of its own deposit
// made with the victim's secret (100) 35, the victim's claim (1000) 36, the repeat reverted 37, a
// fee transfer 38, AttestRoot 39, a relayed claim (100) 40, a burn (100) 41, an odd burn (50)
// reverted 42; a shield (no bridge call) 86, a private claim (100, sponsored) 137, a private burn
// (100) 182. The public claims carry throwaway secrets of deposits on a deleted local anvil.
const V4_BRIDGE: &str = "DZAu3oVeAtBSEBDHcYetD7f5uiiSAFbfVvEW1UW7V5Tm";
const V4_TOKEN_PROGRAM: &str = "9aAAHTmHBeFQovPezFiRp5hUXX9JbqVA8CA4Ut8Q7i2g";
const V4_DEF: &str = "9ZQozP682sekQQq2FYyvvgpjV8DnaedNizSygF7NoLhg";
const V4_USDC: &str = "0xe7f1725e7734ce288f8367e1bb143e90bb3f0512";
const V4_CFG: &str = "0x22f81a90cda145ef87f2cfa37033440388d1ceb14ead17c916ca6a2af332de0f";
/// The stand-in roots recorded in 34 and 39 (the vault's `depositRoot()`).
const V4_ROOT: &str = "0xfe72ee8b28ff6a0c5b0687ec1ac779e3e7db566f03091490f8ab9fe68f7747b5";
const V4_ROOT2: &str = "0x6f0a9204a7a95474c5f31dcb7d1695108a6789b39f0d53b9de8d3234fa175023";
/// The exit commitment burned in 41 (`--exit`).
const V4_EXIT: &str = "0x89dfbf0827f2e7561695948865cb88d6cf2f6e230a045d353b0701169a95f236";
const V4_FIRST: u64 = 20;
const V4_INIT: u64 = 22;
const V4_ATTEST: u64 = 34;
const V4_REPEAT: u64 = 37;
const V4_LAST: u64 = 42;
const V4_CLAIMS: [u64; 3] = [35, 36, 40];
const V4_SHIELD: u64 = 86;
const V4_PCLAIM: u64 = 137;
const V4_PBURN: u64 = 182;

/// The v0.4.0 blocks chain to each other, and the reverted repeat claim in 37 is marked reverted
/// (its receipt says so; the trailing clock transactions have none).
#[test]
fn v040_blocks_link_and_the_reverted_claim_is_marked() {
    let parsed: Vec<_> = (V4_FIRST..=V4_LAST).map(|i| block("v040", i)).collect();
    for w in parsed.windows(2) {
        let (a, b) = (wire::parse_block(&w[0]).unwrap(), wire::parse_block(&w[1]).unwrap());
        assert_eq!(b.header.prev_block_hash, a.hash);
        assert_eq!(b.header.block_id, a.header.block_id + 1);
    }
    let repeat = wire::Block::try_from_slice(&parsed[(V4_REPEAT - V4_FIRST) as usize]).unwrap();
    assert_eq!(repeat.body.receipts.iter().filter(|r| !r.success).count(), 1, "block 37 holds the reverted repeat claim");
    assert!(wire::parse_block(&parsed[(V4_REPEAT - V4_FIRST) as usize]).unwrap().is_reverted(0));
}

fn v4_blocks(from: u64, to: u64) -> Vec<Vec<u8>> {
    (from..=to).map(|i| block("v040", i)).collect()
}

/// The G2 genesis state just before block 20 (the tip hash is 20's parent hash).
fn v4_genesis() -> HostState {
    let b = block("v040", V4_FIRST);
    let p = wire::parse_block(&b).unwrap();
    HostState::genesis(acct(V4_BRIDGE), BlockRef { id: V4_FIRST - 1, hash: p.header.prev_block_hash })
}

fn err(r: Result<Prepared, String>) -> String {
    match r {
        Ok(_) => panic!("accepted"),
        Err(e) => e,
    }
}

/// The statement over the recorded v0.4.0 fixture blocks: their private receipts are LEZ v0.4.0's,
/// so they are checked under v0.4.0's circuit (the guests pin v0.4.1's, `the_v041_pin_refuses_v040_receipts`).
fn native(st: &HostState, blocks: &[Vec<u8>]) -> Result<Prepared, String> {
    prepare_for_circuit(st, blocks.to_vec(), outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V040).map_err(|e| e.to_string())
}

/// The pinned circuit ids are the protocol table's (`networks/lez-protocols.json`).
#[test]
fn the_pinned_circuit_is_the_protocol_tables() {
    let t: serde_json::Value = serde_json::from_str(include_str!("../../../../networks/lez-protocols.json")).unwrap();
    let hex = |b: &[u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    assert_eq!(t["protocols"]["v0.4.1"]["privacy_circuit_id"].as_str().unwrap(), hex(&outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V041));
    assert_eq!(t["protocols"]["v0.4.0"]["privacy_circuit_id"].as_str().unwrap(), hex(&outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V040));
    // the guests pin the circuit of the LEZ tag this tree builds for
    assert_eq!(t["protocols"][outbound_core::LEZ_PROTOCOL]["privacy_circuit_id"].as_str().unwrap(), hex(&outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID));
}

/// The v0.4.1 pin refuses a v0.4.0 privacy receipt: a vault built for v0.4.1 never counts a
/// v0.4.0 chain's private transactions, and the reverse. In a v0.4.0 build the default pin is the
/// fixture's and accepts it.
#[test]
fn the_v041_pin_refuses_v040_receipts() {
    use outbound_core::update::ReceiptVerifier as _;
    let (journal, proof) = private_tx(V4_PCLAIM);
    assert!(NativeVerifier::for_circuit(outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V040).verify(&journal, &proof));
    assert!(!NativeVerifier::for_circuit(outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V041).verify(&journal, &proof));
    if outbound_core::LEZ_PROTOCOL == "v0.4.0" {
        assert!(NativeVerifier::default().verify(&journal, &proof));
        return;
    }
    assert!(!NativeVerifier::default().verify(&journal, &proof));
    let e = err(prepare(&state_before(V4_PCLAIM, before_pclaim()), vec![block("v040", V4_PCLAIM)]).map_err(|e| e.to_string()));
    assert!(e.contains("privacy-circuit receipt does not verify"), "{e}");
}

/// The risc0 3.0.x privacy receipt of an rc1 `private` block: journal frame and proof bytes.
fn rc1_receipt(id: u64) -> (Vec<u8>, Vec<u8>) {
    let f = |ext: &str| std::fs::read(fixtures().join("private").join(format!("rc1-receipt-{id}.{ext}"))).unwrap();
    (f("journal"), f("proof"))
}

/// A v0.4.0 block with its first private transaction's proof replaced by `proof`, its stored hash
/// recomputed (so only the receipt is wrong).
fn with_proof(raw: &[u8], proof: &[u8]) -> Vec<u8> {
    let p = wire::parse_block(raw).unwrap();
    let old = p.txs.iter().find_map(|t| match t {
        wire::ParsedTx::Private { proof, .. } => Some(*proof),
        wire::ParsedTx::Public { .. } => None,
    }).unwrap();
    let at = old.as_ptr() as usize - raw.as_ptr() as usize;
    let mut out = raw[..at - 4].to_vec();
    out.extend_from_slice(&u32::try_from(proof.len()).unwrap().to_le_bytes());
    out.extend_from_slice(proof);
    out.extend_from_slice(&raw[at + old.len()..]);
    let h = wire::block_hash(&out).unwrap();
    out[40..72].copy_from_slice(&h);
    out
}

/// The statement with private receipts accepted unchecked (`AcceptAll`): extraction only.
fn extract_unchecked(st: &HostState, blocks: &[Vec<u8>]) -> Result<Prepared, String> {
    prepare_with_verifier(st, blocks.to_vec(), &mut AcceptAll).map_err(|e| e.to_string())
}

/// The first private transaction of a v0.4.0 fixture block: its receipt journal frame and proof bytes.
fn private_tx(id: u64) -> (Vec<u8>, Vec<u8>) {
    let raw = block("v040", id);
    let p = wire::parse_block(&raw).unwrap();
    p.txs
        .iter()
        .find_map(|t| match t {
            wire::ParsedTx::Private { journal_payload, proof, .. } => Some((wire::journal_frame(journal_payload), proof.to_vec())),
            wire::ParsedTx::Public { .. } => None,
        })
        .unwrap()
}

#[test]
fn every_fixture_block_decodes_strictly_and_hashes_to_its_stored_hash() {
    let mut all: Vec<(String, Vec<u8>)> = (V4_FIRST..=V4_LAST).map(|i| (format!("v040/{i}"), block("v040", i))).collect();
    for i in [V4_SHIELD, V4_PCLAIM, V4_PBURN] {
        all.push((format!("v040/{i}"), block("v040", i)));
    }
    for (name, raw) in &all {
        let whole = wire::Block::try_from_slice(raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&borsh::to_vec(&whole).unwrap(), raw, "{name}: re-encode");
        let p = wire::parse_block(raw).unwrap_or_else(|e| panic!("{name}: {}", e.0));
        assert_eq!(p.header.hash, p.hash, "{name}: hash");
        let mut longer = raw.clone();
        longer.push(0);
        assert!(wire::parse_block(&longer).is_err(), "{name}: trailing byte accepted");
    }
}

#[test]
fn v040_known_answer_natively_and_in_the_executor() {
    let st = v4_genesis();
    let p = native(&st, &v4_blocks(V4_FIRST, V4_LAST)).unwrap();
    let j = &p.out.journal;
    assert_eq!(j.cfg_id, h32(V4_CFG), "cfg id derived from the bridge's Initialize (= the vault's cfgId)");
    assert_eq!(j.prev_state, st.g2.commitment());
    assert_eq!(j.deposit_roots_used, vec![h32(V4_ROOT), h32(V4_ROOT2)], "the stand-in roots recorded in 34 and 39");
    assert_eq!(
        j.claims,
        vec![
            ClaimDelta { token: h20(V4_USDC), denom_index: 0, count: 2 },
            ClaimDelta { token: h20(V4_USDC), denom_index: 1, count: 1 }
        ]
    );
    assert_eq!(j.exits, vec![Exit { token: h20(V4_USDC), denom_index: 0, commitment: h32(V4_EXIT) }], "42's odd burn reverted");
    // the bridge's own counters (`lez-bridge show` after block 42, fixtures/v040/show-final.txt)
    let t = &p.next.view.tokens[0];
    assert_eq!((t.claims.clone(), t.burns.clone(), t.claimed_value, t.burned_value), (vec![2, 1], vec![1, 0], 1_200_000_000, 100_000_000));
    assert_eq!(t.definition, acct(V4_DEF));
    assert_eq!(p.next.view.token_program, acct(V4_TOKEN_PROGRAM));
    assert!(p.next.view.stand_in);
    // three nullifier PDAs (35, 36, 40; the repeat in 37 reverted), each the bridge's PDA of
    // SHA256("RFP022/nfc" | k | dest | token | u256(denom))
    assert_eq!(p.out.batch.nullifiers.len(), 3);
    assert_eq!(p.next.g2.claim_acc.count, 3);
    let tree = p.next.tree().unwrap();
    for n in &p.out.batch.nullifiers {
        assert!(tree.contains(n));
    }
    assert_eq!(p.next.g2.tip.id, V4_LAST);
    assert_eq!(p.next.g2.exit_count, 1);
    assert_eq!(p.next.g2.finality_kind, KIND_TRUSTED_TIP);
    let mut d = UpdateJournal::abi_decode_v1(&p.journal).unwrap();
    assert_eq!((d.claim_acc_root, d.claim_acc_count), ([0; 32], 0), "V1 carries no accumulator fields");
    d.claim_acc_root = j.claim_acc_root;
    d.claim_acc_count = j.claim_acc_count;
    assert_eq!(&d, j);
    // the guest, in the executor, commits exactly the native journal
    let run = execute_trusted_tip(&p).unwrap();
    assert_eq!(run.journal, p.journal);
    assert_eq!(run.stats.blocks, 23);
    assert_eq!(run.stats.inserts, 3);
    println!("v040 20..42: {} user cycles, {} segments; {:?}", run.user_cycles, run.segments, run.stats);
}

/// M6: the failsafe guest runs the same statement and commits the V2 journal of the same update.
#[test]
fn the_failsafe_guest_commits_the_v2_journal() {
    let st = v4_genesis();
    let mut p = native(&st, &v4_blocks(V4_FIRST, V4_LAST)).unwrap();
    p.journal = p.out.journal.abi_encode(JournalVersion::V2);
    let run = execute_guest(&Guest::failsafe(), &p, None).unwrap();
    assert_eq!(run.journal, p.journal);
    let d = UpdateJournal::abi_decode_v2(&run.journal).unwrap();
    assert_eq!(d, p.out.journal);
    assert!(d.wound_down.is_empty() && d.mint_stopped_block == 0, "no wind-down in these blocks");
    assert_ne!(update_image_id_failsafe(), update_image_id_trusted_tip());
}

#[test]
fn split_batches_chain_to_the_same_state() {
    let st = v4_genesis();
    let whole = native(&st, &v4_blocks(V4_FIRST, V4_LAST)).unwrap();
    let a = native(&st, &v4_blocks(V4_FIRST, V4_ATTEST)).unwrap();
    let b = native(&a.next, &v4_blocks(V4_ATTEST + 1, V4_LAST)).unwrap();
    assert_eq!(b.out.journal.prev_state, a.out.journal.new_state, "state chaining");
    assert_eq!(b.next, whole.next, "same state whichever way the blocks are batched");
    assert_eq!(a.out.journal.deposit_roots_used, vec![h32(V4_ROOT)]);
    assert!(a.out.journal.claims.is_empty());
    assert_eq!(b.out.journal.deposit_roots_used, vec![h32(V4_ROOT2)], "each root in the batch that recorded it");
    assert_eq!(b.out.journal.exits, whole.out.journal.exits);
    // a batch ending before the bridge's Initialize has nothing to give the vault: refused
    assert!(err(native(&st, &v4_blocks(V4_FIRST, V4_INIT - 1))).contains("not initialised"));
    // the executor agrees on the second batch (starting from a non-genesis state)
    assert_eq!(execute_trusted_tip(&b).unwrap().journal, b.journal);
}

#[test]
fn broken_chains_and_wrong_states_are_refused() {
    let st = v4_genesis();
    let blocks = v4_blocks(V4_FIRST, V4_LAST);
    // a gap
    let mut gap = blocks.clone();
    gap.remove(3);
    assert!(err(native(&st, &gap)).contains("not the next block id"));
    // reordered
    let mut swapped = blocks.clone();
    swapped.swap(4, 5);
    assert!(err(native(&st, &swapped)).contains("linkage"));
    // the same batch again from the state it produced (a replay)
    let next = native(&st, &blocks).unwrap().next;
    assert!(err(native(&next, &blocks)).contains("not the next block id"));
    // a byte changed inside a transaction: the stored hash no longer matches
    let mut t = blocks.clone();
    let n = t[7].len();
    t[7][n - 20] ^= 1;
    let e = err(native(&st, &t));
    assert!(e.contains("stored hash") || e.contains("decode"), "{e}");
    // the stored hash itself changed: the next block's parent link breaks
    let mut t = blocks.clone();
    t[2][40] ^= 1;
    assert!(err(native(&st, &t)).contains("stored hash"));
    // a view that is not the committed one
    let mut bad = st.clone();
    bad.view.stand_in = true;
    assert!(err(native(&bad, &blocks)).contains("view"));
    // a state made by another finality source
    let mut other = st.clone();
    other.g2.finality_kind = KIND_LOGOS_LIGHT_CLIENT;
    assert!(err(native(&other, &blocks)).contains("finality source"));
    // empty
    assert!(native(&st, &[]).is_err());
}

#[test]
fn the_trusted_tip_must_be_the_last_block_and_the_witnesses_must_be_used() {
    let st = v4_genesis();
    let blocks = v4_blocks(V4_FIRST, V4_LAST);
    let p = native(&st, &blocks).unwrap();
    // the guest refuses a TrustedTip witness naming another block
    let mut h: GuestHeader = p.header.clone();
    h.finality = borsh::to_vec(&BlockRef { id: V4_LAST - 1, hash: p.next.g2.tip.hash }).unwrap();
    let e = execute(OUTBOUND_GUEST_TRUSTED_TIP_ELF, update_image_id_trusted_tip(), &h, &p.blocks, &[]).err().unwrap();
    assert!(format!("{e:#}").contains("trusted tip"), "{e:#}");
    // a missing accumulator witness
    let mut h = p.header.clone();
    h.inserts.pop();
    let e = execute(OUTBOUND_GUEST_TRUSTED_TIP_ELF, update_image_id_trusted_tip(), &h, &p.blocks, &[]).err().unwrap();
    assert!(format!("{e:#}").contains("accumulator"), "{e:#}");
    // a spare one
    let mut h = p.header.clone();
    h.inserts.push(h.inserts[0].clone());
    let e = execute(OUTBOUND_GUEST_TRUSTED_TIP_ELF, update_image_id_trusted_tip(), &h, &p.blocks, &[]).err().unwrap();
    assert!(format!("{e:#}").contains("unused accumulator"), "{e:#}");
}

#[test]
fn the_release_image_differs_and_refuses_until_the_light_client_exists() {
    assert_ne!(update_image_id_trusted_tip(), update_image_id_release());
    assert_ne!(update_image_id_release(), release_image_id());
    let p = native(&v4_genesis(), &v4_blocks(V4_FIRST, V4_LAST)).unwrap();
    // its input would need a light-client state; even with this one it stops at finality
    let mut h = p.header.clone();
    h.prev.finality_kind = KIND_LOGOS_LIGHT_CLIENT;
    let e = execute(OUTBOUND_GUEST_ELF, update_image_id_release(), &h, &p.blocks, &[]).err().unwrap();
    assert!(format!("{e:#}").contains("not implemented"), "{e:#}");
    // and it refuses a TrustedTip state outright
    let e = execute(OUTBOUND_GUEST_ELF, update_image_id_release(), &p.header, &p.blocks, &[]).err().unwrap();
    assert!(format!("{e:#}").contains("another finality source"), "{e:#}");
}

/// A spent nullifier spent again in a later batch (the sequencer let a repeat claim through) is
/// refused by the accumulator.
#[test]
fn a_repeat_claim_the_sequencer_applied_is_refused() {
    let st = v4_genesis();
    let a = native(&st, &v4_blocks(V4_FIRST, V4_CLAIMS[0])).unwrap();
    // pretend block 35's claim had already been seen: its nullifier PDA is in the tree
    let mut pre = st.clone();
    let mut tree = pre.tree().unwrap();
    tree.insert(&a.out.batch.nullifiers[0]).unwrap();
    pre.leaves = tree.leaves().to_vec();
    pre.g2.claim_acc = tree.state();
    let e = err(native(&pre, &v4_blocks(V4_FIRST, V4_CLAIMS[0])));
    assert!(e.contains("already spent"), "{e}");
}

fn v4_view() -> BridgeView {
    native(&v4_genesis(), &v4_blocks(V4_FIRST, V4_ATTEST)).unwrap().next.view
}

/// Transactions the sequencer marked successful that the bridge would have refused.
#[test]
fn applied_transactions_the_bridge_would_refuse_stop_the_update() {
    let bridge = AccountId::new(acct(V4_BRIDGE));
    let tp = AccountId::new(acct(V4_TOKEN_PROGRAM));
    let def = AccountId::new(acct(V4_DEF));
    let config = Actor::new(bridge_core::config_address(&bridge), bridge);
    let at = At { block_id: 1, tx: 0 };
    let burn = |amount: u128| RootCall {
        to: Actor::new(AccountId::new([7; 32]), tp),
        message: borsh::to_vec(&bridge_token_core::Message::BurnWithNotice { definition: def, amount, notify: config, memo: [9; 32] }).unwrap(),
    };
    let run = |view: &mut BridgeView, root: &RootCall| {
        let mut out = BatchOut::default();
        Extractor::new(bridge, view, &mut out).root(at, root).map(|()| out)
    };
    let mut v = v4_view();
    // not a denomination
    assert!(matches!(run(&mut v, &burn(50_000_000)), Err(G2Error::Inconsistent { what, .. }) if what.contains("one denomination")));
    // above the claimed value (nothing claimed yet at 34)
    assert!(matches!(run(&mut v, &burn(100_000_000)), Err(G2Error::Inconsistent { what, .. }) if what.contains("burns exceed claims")));
    // a burn notifying another actor is not ours
    let mut other = burn(100_000_000);
    other.message = borsh::to_vec(&bridge_token_core::Message::BurnWithNotice {
        definition: def,
        amount: 100_000_000,
        notify: Actor::new(AccountId::new([1; 32]), bridge),
        memo: [9; 32],
    })
    .unwrap();
    assert_eq!(run(&mut v, &other).unwrap(), BatchOut::default());
    // a claim of an unregistered token
    let claim = |eth_token: [u8; 20], denom: u128, secret: [u8; 32]| RootCall {
        to: Actor::new(AccountId::new([5; 32]), bridge),
        message: borsh::to_vec(&bridge_core::Message::Instruction(bridge_core::Instruction::Claim {
            eth_token,
            denom_index: 0,
            denom,
            root: [0; 32],
            leaf_index: 0,
            path: vec![],
            secret,
            cfg_id: [0; 32],
            recipient_opening: None,
        }))
        .unwrap(),
    };
    assert!(matches!(run(&mut v, &claim([3; 20], 100_000_000, [1; 32])), Err(G2Error::Inconsistent { what, .. }) if what.contains("not registered")));
    assert!(matches!(run(&mut v, &claim(h20(V4_USDC), 7, [1; 32])), Err(G2Error::Inconsistent { what, .. }) if what.contains("wrong amount")));
    // a good claim: counted, nullifier PDA = the bridge's PDA of
    // SHA256("RFP022/nfc" | k | signer | token | u256(denom)), the signer being the root call's account
    let out = run(&mut v, &claim(h20(V4_USDC), 100_000_000, [1; 32])).unwrap();
    let nf = claim_nullifier(&[1; 32], &AccountId::new([5; 32]), &h20(V4_USDC), 100_000_000);
    assert_eq!(out.nullifiers, vec![*nullifier_address(&bridge, &nf).value()]);
    // the same secret claimed by another signer is another nullifier (review H2)
    let mut other_signer = claim(h20(V4_USDC), 100_000_000, [1; 32]);
    other_signer.to = Actor::new(AccountId::new([6; 32]), bridge);
    let out2 = run(&mut v, &other_signer).unwrap();
    assert_ne!(out2.nullifiers, out.nullifiers);
    // a second Init
    let init = RootCall {
        to: Actor::new(AccountId::new([5; 32]), bridge),
        message: borsh::to_vec(&bridge_core::Message::Instruction(bridge_core::Instruction::Init {
            vault: [0; 20],
            evm_chain_id: 1,
            lez_chain_id: [0; 32],
            zone_id: [0; 32],
            token_program: tp,
            freezer: tp,
            attestor: tp,
        }))
        .unwrap(),
    };
    assert!(matches!(run(&mut v, &init), Err(G2Error::Inconsistent { what, .. }) if what.contains("twice")));
    // an Initialize not signed by the header account (the bridge program id) is refused by the
    // bridge, so an applied one is the sequencer's fault
    let initialize = |signer: AccountId| RootCall {
        to: Actor::new(signer, bridge),
        message: borsh::to_vec(&bridge_core::Message::Instruction(bridge_core::Instruction::Initialize {
            admin: tp,
            vault: [1; 20],
            evm_chain_id: 1,
            lez_chain_id: [1; 32],
            token_program: tp,
            freezer: tp,
            attestor: tp,
        }))
        .unwrap(),
    };
    let mut fresh = BridgeView::default();
    assert!(matches!(run(&mut fresh, &initialize(AccountId::new([5; 32]))), Err(G2Error::Inconsistent { what, .. }) if what.contains("header account")));
    run(&mut fresh, &initialize(bridge)).unwrap();
    let zone = bridge_core::source_id(&bridge_core::RootSource::StandIn);
    assert_eq!(fresh.cfg_id, bridge_core::cfg_id(1, &[1; 20], &[1; 32], &zone, &bridge));
}

#[test]
fn journal_abi_layout() {
    let j = UpdateJournal {
        cfg_id: [1; 32],
        prev_state: [2; 32],
        new_state: [3; 32],
        deposit_roots_used: vec![[4; 32]],
        claims: vec![ClaimDelta { token: [5; 20], denom_index: 1, count: 2 }],
        exits: vec![Exit { token: [6; 20], denom_index: 0, commitment: [7; 32] }, Exit { token: [0; 20], denom_index: 2, commitment: [8; 32] }],
        claim_acc_root: [9; 32],
        claim_acc_count: 3,
        wound_down: vec![[10; 20]],
        mint_stopped_block: 42,
    };
    let b = j.abi_encode(JournalVersion::V1);
    let w = |i: usize| &b[32 * i..32 * i + 32];
    let u = |i: usize| u64::from_be_bytes(w(i)[24..].try_into().unwrap());
    assert_eq!(b.len(), 32 * (1 + 6 + 2 + 4 + 7));
    assert_eq!(u(0), 32, "outer offset of the dynamic tuple");
    assert_eq!((w(1), w(2), w(3)), (&[1u8; 32][..], &[2u8; 32][..], &[3u8; 32][..]));
    assert_eq!((u(4), u(5), u(6)), (192, 256, 384), "offsets from the tuple start");
    assert_eq!((u(7), w(8)), (1, &[4u8; 32][..]));
    assert_eq!((u(9), &w(10)[12..], u(11), u(12)), (1, &[5u8; 20][..], 1, 2));
    assert_eq!((u(13), &w(14)[12..], u(15), w(16)), (2, &[6u8; 20][..], 0, &[7u8; 32][..]));
    let mut back = UpdateJournal::abi_decode_v1(&b).unwrap();
    back.claim_acc_root = j.claim_acc_root;
    back.claim_acc_count = j.claim_acc_count;
    back.wound_down = j.wound_down.clone();
    back.mint_stopped_block = j.mint_stopped_block;
    assert_eq!(back, j);
    // V2 appends four fields to the tuple head (claimAccRoot, claimAccCount, offset(woundDown), mintStoppedBlock) and one tail
    let b2 = j.abi_encode(JournalVersion::V2);
    assert_eq!(b2.len(), b.len() + 32 * 4 + 32 * 2);
    assert_eq!(&b2[32 * 7..32 * 8], &[9u8; 32][..]);
    assert_eq!(u64::from_be_bytes(b2[32 * 10 + 24..32 * 11].try_into().unwrap()), 42);
    assert_eq!(UpdateJournal::abi_decode_v2(&b2), Some(j.clone()));
    let mut dirty = b.clone();
    dirty[32 * 10 + 3] = 1; // non-zero address padding
    assert!(UpdateJournal::abi_decode_v1(&dirty).is_none());
}

#[test]
fn the_state_commitment_binds_every_field() {
    let base = G2State::genesis(KIND_TRUSTED_TIP, [1; 32], BlockRef { id: 5, hash: [2; 32] });
    let c = base.commitment();
    let muts: Vec<Box<dyn Fn(&mut G2State)>> = vec![
        Box::new(|s| s.finality_kind = KIND_LOGOS_LIGHT_CLIENT),
        Box::new(|s| s.l1_state[0] ^= 1),
        Box::new(|s| s.bridge_program[0] ^= 1),
        Box::new(|s| s.tip.id += 1),
        Box::new(|s| s.tip.hash[0] ^= 1),
        Box::new(|s| s.claim_acc.root[0] ^= 1),
        Box::new(|s| s.claim_acc.count += 1),
        Box::new(|s| s.view_hash[0] ^= 1),
        Box::new(|s| s.exit_count += 1),
        Box::new(|s| s.wound_down.push([0; 20])),
    ];
    for m in muts {
        let mut s = base.clone();
        m(&mut s);
        assert_ne!(s.commitment(), c);
    }
}

// ------------------------------------------------------------------------------- private

fn tok(eth: &str, def: &str, denoms: &[u128], claims: &[u64], burns: &[u64], cv: u128, bv: u128) -> TokenView {
    TokenView { eth_token: h20(eth), definition: acct(def), denoms: denoms.to_vec(), claims: claims.to_vec(), burns: burns.to_vec(), claimed_value: cv, burned_value: bv }
}

/// The v040 bridge config with these counters (`lez-bridge show`: claims [2, 1], burns [1, 0]
/// after block 42, fixtures/v040/show-final.txt; [3, 1] and [2, 0] after 182).
fn v4_pview(claims: &[u64], burns: &[u64], cv: u128, bv: u128) -> BridgeView {
    BridgeView {
        initialized: true,
        cfg_id: h32(V4_CFG),
        token_program: acct(V4_TOKEN_PROGRAM),
        stand_in: true,
        tokens: vec![tok(V4_USDC, V4_DEF, &[100_000_000, 1_000_000_000], claims, burns, cv, bv)],
    }
}

/// Before the private claim in 137.
fn before_pclaim() -> BridgeView {
    v4_pview(&[2, 1], &[1, 0], 1_200_000_000, 100_000_000)
}

/// Before the private burn in 182 (after the private claim).
fn before_pburn() -> BridgeView {
    v4_pview(&[3, 1], &[1, 0], 1_300_000_000, 100_000_000)
}

/// private5's bridge config before block 782 (`lez-bridge show`, run/private5; rc1 fixtures).
fn private5_view(claims: &[u64], burns: &[u64], cv: u128, bv: u128) -> BridgeView {
    BridgeView {
        initialized: true,
        cfg_id: h32("0x5a5052abbd25f33c42a9460ac7da7ed7a0ef44058455dfe780e7374a82f9d6e5"),
        token_program: acct("BS5aAhTshWXLQxn16DwfTJwnDZhyDyxEZj4AkMUPrp9D"),
        stand_in: true,
        tokens: vec![tok("0x1613beb3b2c4f22ee086b2b38c1476a3ce7f78e8", "FJAT3Fz5SWJKoxkcXtprTJxcMyAG888FLv7Mk2HkteMs", &[100_000_000, 1_000_000_000], claims, burns, cv, bv)],
    }
}
const PRIVATE5_BRIDGE: &str = "E4ZJuR5AA7Zf1exBDA6zmdrAoBCw2jX7gSUR696LSpNv";

/// sepolia2's bridge config before block 4998 (one public attested claim, block 2853).
fn sepolia2_view() -> BridgeView {
    BridgeView {
        initialized: true,
        cfg_id: h32("0x7f1ab05e910781ef1c6bd7747b8221372377dc785bc09e303e687d2d4f284b11"),
        token_program: acct("4VScJ7mtwaanQ5gcSZZw2iAMHYAbLrVmbYKwEGx2eSex"),
        stand_in: false,
        tokens: vec![
            tok("0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e", "FBqNAwJs9T4eNDw9pQXxXrLZNcnR1sTnnBEYzhudLQZJ", &[100_000_000, 1_000_000_000, 10_000_000_000], &[1, 0, 0], &[0, 0, 0], 100_000_000, 0),
            tok("0x0000000000000000000000000000000000000000", "CswQqK9jzUHf5sraiM8G9HfgMT2bcJ8GhVpbAA9trwQ6", &[10_000_000_000_000_000, 100_000_000_000_000_000, 1_000_000_000_000_000_000], &[0, 0, 0], &[0, 0, 0], 0, 0),
        ],
    }
}
const SEPOLIA2_BRIDGE: &str = "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7";

/// A state at `id - 1` with this view (the hash of block id - 1 is block id's parent hash).
fn state_before_in(dir: &str, bridge: &str, id: u64, view: BridgeView) -> HostState {
    let raw = block(dir, id);
    let p = wire::parse_block(&raw).unwrap();
    let mut s = HostState::genesis(acct(bridge), BlockRef { id: id - 1, hash: p.header.prev_block_hash });
    s.g2.view_hash = view.hash();
    s.view = view;
    s
}

fn state_before(id: u64, view: BridgeView) -> HostState {
    state_before_in("v040", V4_BRIDGE, id, view)
}

/// The hand-written views are the ones the public blocks lead to.
#[test]
fn the_private_fixtures_start_from_the_public_runs_view() {
    let p = native(&v4_genesis(), &v4_blocks(V4_FIRST, V4_LAST)).unwrap();
    assert_eq!(p.next.view, before_pclaim());
    let q = native(&state_before(V4_PCLAIM, before_pclaim()), &[block("v040", V4_PCLAIM)]).unwrap();
    assert_eq!(q.next.view, before_pburn());
    let r = native(&state_before(V4_PBURN, before_pburn()), &[block("v040", V4_PBURN)]).unwrap();
    assert_eq!(r.next.view, v4_pview(&[3, 1], &[2, 0], 1_300_000_000, 200_000_000), "`lez-bridge show` after 182");
    // the shield in 86 carries no bridge call
    let s = native(&state_before(V4_SHIELD, before_pclaim()), &[block("v040", V4_SHIELD)]).unwrap();
    assert_eq!(s.out.stats.private_verified, 0);
    assert_eq!(s.next.view, before_pclaim());
}

#[test]
fn private_claims_and_burns_extract() {
    // 137: a stand-in private claim of 100 (one-time recipient, sponsored by the float)
    for p in [
        extract_unchecked(&state_before(V4_PCLAIM, before_pclaim()), &[block("v040", V4_PCLAIM)]).unwrap(),
        native(&state_before(V4_PCLAIM, before_pclaim()), &[block("v040", V4_PCLAIM)]).unwrap(),
    ] {
        assert_eq!(p.out.stats.private_verified, 1, "one private transaction reaches the bridge");
        assert_eq!(p.out.journal.claims, vec![ClaimDelta { token: h20(V4_USDC), denom_index: 0, count: 1 }]);
        assert_eq!(p.out.batch.nullifiers.len(), 1);
        assert!(p.out.journal.deposit_roots_used.is_empty(), "a private claim publishes no root (it was recorded by AttestRoot earlier)");
    }
    // 182: a private burn of 100 (after claims [3, 1])
    for p in [
        extract_unchecked(&state_before(V4_PBURN, before_pburn()), &[block("v040", V4_PBURN)]).unwrap(),
        native(&state_before(V4_PBURN, before_pburn()), &[block("v040", V4_PBURN)]).unwrap(),
    ] {
        assert_eq!(p.out.stats.private_verified, 1);
        assert_eq!(p.out.journal.exits.len(), 1);
        assert_eq!(p.out.journal.exits[0].denom_index, 0);
        assert_eq!(p.next.view.tokens[0].burns, vec![2, 0]);
    }
}

/// sepolia2 4998: a private ATTESTED claim (RFP-021). No LEZ v0.4.0 block of one is recorded yet,
/// so this fails on the rc1 block's wire format (`DecodeError("private public_context")`) until one is:
/// a known failure since port-v040 (82795ba), ignored so the suite's result means something. Record
/// a private attested claim on a v0.4.0 (or v0.4.1) chain, put it in `fixtures/v040/`, point this at it.
#[test]
#[ignore = "no LEZ v0.4.x block of a private attested claim is recorded yet; the rc1 block 4998 does not decode on v0.4 (known since port-v040)"]
fn private_attested_claim_extracts() {
    let p = extract_unchecked(&state_before_in("private", SEPOLIA2_BRIDGE, 4998, sepolia2_view()), &[block("private", 4998)]).unwrap();
    assert_eq!(p.out.stats.private_verified, 1);
    assert_eq!(p.out.journal.claims, vec![ClaimDelta { token: h20("0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e"), denom_index: 0, count: 1 }]);
    assert_eq!(p.next.view.tokens[0].claims, vec![2, 0, 0], "= `lez-bridge show` for sepolia2 today");
    assert!(p.out.journal.deposit_roots_used.is_empty(), "the attested path publishes no root");
    // its SpendClaim delivery names the nullifier PDA and carries the seed that derives it
    let raw = block("private", 4998);
    let bp = AccountId::new(acct(SEPOLIA2_BRIDGE));
    let key = p.out.batch.nullifiers[0];
    assert_eq!(spend_claim_deliveries(&raw, &bp, key), 1, "block 4998: one SpendClaim delivery to the key, with its seed");
}

/// The 3.0.x receipts of the rc1 fixtures (LEZ rc3 made them with the same risc0 3.0.5) are refused
/// by the risc0 3.1 verifier under any circuit id, natively and so in the statement.
#[test]
fn a_risc0_3_0_privacy_receipt_is_refused_by_the_3_1_verifier() {
    use outbound_core::update::ReceiptVerifier as _;
    for id in [782, 884, 4998] {
        let (journal, proof) = rc1_receipt(id);
        assert!(!NativeVerifier::for_circuit(outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_RC1).verify(&journal, &proof), "block {id}");
        assert!(!NativeVerifier::default().verify(&journal, &proof), "block {id}");
    }
    // the private claim of 137 carrying a 3.0 receipt instead of its own: the statement refuses it
    let (_, old) = rc1_receipt(782);
    let forged = with_proof(&block("v040", V4_PCLAIM), &old);
    let e = err(native(&state_before(V4_PCLAIM, before_pclaim()), &[forged]));
    assert!(e.contains("privacy-circuit receipt does not verify"), "{e}");
}

#[test]
fn a_tampered_private_boundary_fails_its_receipt() {
    let (journal, proof) = private_tx(V4_PCLAIM);
    use outbound_core::update::ReceiptVerifier as _;
    let v040 = || NativeVerifier::for_circuit(outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V040);
    assert!(v040().verify(&journal, &proof));
    for at in [4, journal.len() / 2, journal.len() - 1] {
        let mut j = journal.clone();
        j[at] ^= 1;
        assert!(!v040().verify(&j, &proof), "byte {at}");
    }
    // a damaged seal does not verify
    let mut wrong = proof.clone();
    let n = wrong.len();
    wrong[n / 2] ^= 1;
    assert!(!v040().verify(&journal, &wrong));
    // under another circuit id (LEZ rc1's) the v0.4.0 receipt does not verify: the pin matters
    assert_ne!(outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V040, outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_RC1);
    assert!(!NativeVerifier::for_circuit(outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_RC1).verify(&journal, &proof));
}

/// Previously tested the rc3 `unchecked-private` workaround (taking private transactions without
/// assumptions). On LEZ v0.4.0, `outbound_guest_trusted_tip` verifies privacy receipts by default
/// (risc0 3.1.0 unified), and the `private` fixtures are pre-v0.4.0 wire format + risc0 3.0.x.
#[test]
#[ignore = "tests the unchecked-private workaround, off by default on LEZ v0.4.0 (D25; its rc1 fixtures no longer decode); kept as the record of what it checked"]
fn the_trusted_tip_guest_extracts_private_transactions_without_receipts() {
    for (id, st) in [
        (4998, state_before_in("private", SEPOLIA2_BRIDGE, 4998, sepolia2_view())),
        (782, state_before_in("private", PRIVATE5_BRIDGE, 782, private5_view(&[0, 0], &[0, 0], 0, 0))),
        (884, state_before_in("private", PRIVATE5_BRIDGE, 884, private5_view(&[1, 1], &[0, 0], 1_100_000_000, 0))),
    ] {
        let p = native(&st, &[block("private", id)]).unwrap();
        assert!(p.receipts.is_empty(), "block {id}: no receipt kept, none passed");
        assert_eq!(p.out.stats.private_verified, 1, "block {id}: one private transaction reaches the bridge");
        let run = execute_trusted_tip(&p).unwrap();
        assert_eq!(run.assumptions, 0);
        assert_eq!(run.journal, p.journal, "block {id}");
        println!("block {id} ({} bytes, private): {} user cycles, {} segments, 0 assumptions", p.blocks[0].len(), run.user_cycles, run.segments);
    }
    // the same as the receipt-checking statement would extract (AcceptAll vs SequencerTrusted)
    let st = state_before_in("private", PRIVATE5_BRIDGE, 884, private5_view(&[1, 1], &[0, 0], 1_100_000_000, 0));
    assert_eq!(native(&st, &[block("private", 884)]).unwrap().journal, extract_unchecked(&st, &[block("private", 884)]).unwrap().journal);
}

/// The receipt-checking statement with a receipt as an assumption. The recorded private blocks carry
/// LEZ v0.4.0 receipts, so this runs in a v0.4.0 build only: a v0.4.1 build's guests pin v0.4.1's
/// circuit and cannot resolve `env::verify` until v0.4.1 private fixtures are recorded
/// (`public-demo/v040/record-fixtures.sh private` on a v0.4.1 chain: real proofs, the owner's run).
#[test]
fn a_private_claim_in_the_executor_uses_its_receipt_as_an_assumption() {
    if outbound_core::LEZ_PROTOCOL != "v0.4.0" {
        println!("SKIPPED in a LEZ {} build: no private fixture block of that release yet", outbound_core::LEZ_PROTOCOL);
        return;
    }
    for (id, view) in [(V4_PCLAIM, before_pclaim()), (V4_PBURN, before_pburn())] {
        let p = native(&state_before(id, view), &[block("v040", id)]).unwrap();
        assert_eq!(p.receipts.len(), 1, "block {id}: the receipt is kept for the executor");
        let run = execute_trusted_tip(&p).unwrap();
        assert_eq!(run.assumptions, 1);
        assert_eq!(run.stats.private_verified, 1);
        assert_eq!(run.journal, p.journal, "block {id}");
        println!("block {id} ({} bytes, private): {} user cycles, {} segments; {:?}", p.blocks[0].len(), run.user_cycles, run.segments, run.stats);
        // without the receipt the executor cannot resolve env::verify
        assert!(execute(OUTBOUND_GUEST_TRUSTED_TIP_ELF, update_image_id_trusted_tip(), &p.header, &p.blocks, &[]).is_err());
    }
}

#[test]
fn accept_all_extracts_the_same_as_native_verification() {
    let st = state_before(V4_PBURN, before_pburn());
    let blocks = [block("v040", V4_PBURN)];
    let input = UpdateInput { prev: st.g2.clone(), view: st.view.clone(), finality: borsh::to_vec(&BlockRef { id: V4_PBURN, hash: wire::parse_block(&blocks[0]).unwrap().hash }).unwrap(), blocks: vec![&blocks[0]] };
    let mut acc = HostAcc { tree: st.tree().unwrap(), witnesses: vec![] };
    let a = update::<TrustedTip>(&input, &mut acc, &mut AcceptAll, &NoMeter).unwrap();
    assert_eq!(a.journal, native(&st, &blocks).unwrap().out.journal);
}

/// The private SpendClaim deliveries of a block to `key` whose seed derives it.
fn spend_claim_deliveries(raw: &[u8], bp: &AccountId, key: [u8; 32]) -> usize {
    use lee_core::execution_state::BoundaryStep;
    let parsed = wire::parse_block(raw).unwrap();
    let mut found = 0;
    for tx in &parsed.txs {
        let wire::ParsedTx::Private { execution, .. } = tx else { continue };
        for s in &execution.boundary {
            let BoundaryStep::PrivateToPublic(d) = s else { continue };
            if *d.envelope.to.account_id.value() != key {
                continue;
            }
            assert!(d.pda_seeds.iter().any(|seed| AccountId::for_public_pda(bp, seed) == d.envelope.to.account_id), "seed");
            found += 1;
        }
    }
    found
}

/// The accumulator key is the claim nullifier PDA's account id. In both privacy modes it is
/// public: a private claim's `SpendClaim` delivery names the PDA and carries the seed that
/// derives it (`with_pda_seeds`), and a public claim lists the PDA among its public actors.
#[test]
fn the_nullifier_pda_and_its_seed_are_public_in_both_modes() {
    let bp = AccountId::new(acct(V4_BRIDGE));
    let raw = block("v040", V4_PCLAIM);
    let p = extract_unchecked(&state_before(V4_PCLAIM, before_pclaim()), &[raw.clone()]).unwrap();
    assert_eq!(spend_claim_deliveries(&raw, &bp, p.out.batch.nullifiers[0]), 1, "block 137: one SpendClaim delivery to the key, with its seed");
    // Public claims: the PDA of the nullifier computed from the published claim (secret, the root
    // call's account as dest, token, denom) is among the transaction's public actors.
    for id in V4_CLAIMS {
        let raw = block("v040", id);
        let whole = wire::Block::try_from_slice(&raw).unwrap();
        let in_actors = whole.body.transactions.iter().any(|t| match t {
            wire::LeeTransaction::Public(tx) => {
                let root = &tx.message.execution.root;
                let Ok(bridge_core::Message::Instruction(bridge_core::Instruction::Claim { secret, eth_token, denom, .. })) =
                    borsh::from_slice::<bridge_core::Message>(&root.message)
                else {
                    return false;
                };
                let nf = claim_nullifier(&secret, &root.to.account_id, &eth_token, denom);
                let pda = nullifier_address(&bp, &nf);
                tx.message.public_context.actors.keys().any(|a| a.account_id == pda)
            }
            wire::LeeTransaction::PrivacyPreserving(_) => false,
        });
        assert!(in_actors, "block {id}: the claim's nullifier PDA is among the public claim's actors");
    }
}

/// The key G2 derives for a public claim (the new nullifier, with the root call's account as
/// `dest`) is exactly the nullifier PDA the FIXED program spent in that transaction: the claims of
/// the v040 run, two by the same secret for two accounts (review H2) and one relayed.
#[test]
fn the_fixed_programs_nullifier_pda_is_the_key_g2_derives() {
    let bridge = AccountId::new(acct(V4_BRIDGE));
    let mut keys = Vec::new();
    for id in V4_CLAIMS {
        let raw = block("v040", id);
        let whole = wire::Block::try_from_slice(&raw).unwrap();
        for (i, t) in whole.body.transactions.iter().enumerate() {
            let wire::LeeTransaction::Public(tx) = t else { continue };
            let root = &tx.message.execution.root;
            if root.to.program_account_id != bridge {
                continue;
            }
            let mut view = BridgeView {
                initialized: true,
                cfg_id: [0; 32],
                token_program: acct(V4_TOKEN_PROGRAM),
                stand_in: true,
                tokens: vec![tok(V4_USDC, V4_DEF, &[100_000_000, 1_000_000_000], &[0, 0], &[0, 0], 0, 0)],
            };
            let mut out = BatchOut::default();
            Extractor::new(bridge, &mut view, &mut out).root(At { block_id: id, tx: i }, root).unwrap();
            assert_eq!(out.nullifiers.len(), 1, "block {id}");
            let key = out.nullifiers[0];
            assert!(
                tx.message.public_context.actors.keys().any(|a| *a.account_id.value() == key),
                "block {id}: G2's key is not the nullifier PDA the fixed program spent"
            );
            keys.push(key);
        }
    }
    assert_eq!(keys.len(), 3, "three public claims");
    assert!(keys[0] != keys[1], "the same secret for two accounts gives two nullifiers");
}

// ------------------------------------------------------------------------------- proving path
// Nothing here proves: the gate, the receipt check and the guest pin are tested on their own,
// the receipt check on a real succinct receipt (an rc1 privacy-circuit receipt from a fixture).

fn no_r0vm() -> Vec<PathBuf> {
    vec![PathBuf::from("/nonexistent/r0vm")]
}

fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
}

#[test]
fn the_prove_gate_admits_only_the_local_cpu_prover() {
    let ok: &[(&str, &str)] = &[("RISC0_PROVER", "local"), ("RAYON_NUM_THREADS", "4")];
    prove_gate(env_of(ok), &no_r0vm()).unwrap();
    for (pairs, want) in [
        (&[("RAYON_NUM_THREADS", "4")][..], "RISC0_PROVER"),
        (&[("RISC0_PROVER", "ipc"), ("RAYON_NUM_THREADS", "4")][..], "RISC0_PROVER"),
        (&[("RISC0_PROVER", "local")][..], "RAYON_NUM_THREADS"),
        (&[("RISC0_PROVER", "local"), ("RAYON_NUM_THREADS", "8")][..], "RAYON_NUM_THREADS"),
        (&[("RISC0_PROVER", "local"), ("RAYON_NUM_THREADS", "4"), ("RISC0_DEV_MODE", "1")][..], "RISC0_DEV_MODE"),
        (&[("RISC0_PROVER", "local"), ("RAYON_NUM_THREADS", "4"), ("RISC0_SERVER_PATH", "/x/r0vm")][..], "RISC0_SERVER_PATH"),
        (&[("RISC0_PROVER", "local"), ("RAYON_NUM_THREADS", "4"), ("BONSAI_API_KEY", "k")][..], "BONSAI_API_KEY"),
    ] {
        let pairs: &'static [(&'static str, &'static str)] = Box::leak(pairs.to_vec().into_boxed_slice());
        let e = prove_gate(env_of(pairs), &no_r0vm()).unwrap_err().to_string();
        assert!(e.contains(want), "{pairs:?}: {e}");
    }
    // an r0vm anywhere it could be picked up refuses
    let dir = std::env::temp_dir().join(format!("r0vm-gate-{}", std::process::id()));
    std::fs::create_dir_all(dir.join(".risc0/extensions/v3.0.5-cargo-risczero")).unwrap();
    std::fs::write(dir.join(".risc0/extensions/v3.0.5-cargo-risczero/r0vm"), b"").unwrap();
    let c = r0vm_candidates(Some("/usr/bin:/bin"), Some(dir.to_str().unwrap()));
    let e = prove_gate(env_of(ok), &c).unwrap_err().to_string();
    assert!(e.contains("an r0vm exists"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Runs today: a real (risc0 3.0.x) succinct receipt survives the file round trip and is refused
/// by the 3.1 verifier; a fake receipt is refused as fake.
#[test]
fn check_receipt_refuses_fakes_and_3_0_receipts() {
    use risc0_zkvm::{FakeReceipt, InnerReceipt, MaybePruned, Receipt, ReceiptClaim, sha::Digest};
    let (journal, proof) = rc1_receipt(4998);
    let r = Receipt::new(borsh::from_slice::<InnerReceipt>(&proof).unwrap(), journal.clone());
    let rc1 = outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_RC1;
    let f = std::env::temp_dir().join(format!("receipt3-{}.bin", std::process::id()));
    save_receipt(&r, &f).unwrap();
    let back = load_receipt(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert_eq!(borsh::to_vec(&back).unwrap(), borsh::to_vec(&r).unwrap());
    let e = check_receipt(&r, rc1, Some(&journal)).unwrap_err().to_string();
    assert!(e.contains("does not verify"), "{e}");
    let claim = ReceiptClaim::ok(Digest::from_bytes(rc1), MaybePruned::Pruned(Digest::from(sha256(&journal))));
    let fake = Receipt::new(InnerReceipt::Fake(FakeReceipt::new(claim)), journal.clone());
    assert!(check_receipt(&fake, rc1, Some(&journal)).unwrap_err().to_string().contains("fake"));
}

#[test]
fn check_receipt_verifies_a_real_succinct_receipt_and_refuses_the_rest() {
    use risc0_zkvm::{FakeReceipt, InnerReceipt, MaybePruned, Receipt, ReceiptClaim, sha::Digest};
    let p = native(&state_before(V4_PCLAIM, before_pclaim()), &[block("v040", V4_PCLAIM)]).unwrap();
    let r = &p.receipts[0];
    // the circuit the receipt was made under (LEZ v0.4.0's)
    let circuit = outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_V040;
    let j = r.journal.bytes.clone();
    assert_eq!(check_receipt(r, circuit, Some(&j)).unwrap(), "succinct");
    // round trip through the receipt file
    let f = std::env::temp_dir().join(format!("receipt-{}.bin", std::process::id()));
    save_receipt(r, &f).unwrap();
    let back = load_receipt(&f).unwrap();
    std::fs::remove_file(&f).unwrap();
    assert_eq!(check_receipt(&back, circuit, Some(&j)).unwrap(), "succinct");
    // another image id, another journal, a tampered journal, a fake receipt: refused
    assert!(check_receipt(r, outbound_core::PRIVACY_PRESERVING_CIRCUIT_ID_RC1, None).is_err());
    assert!(check_receipt(r, circuit, Some(b"other")).unwrap_err().to_string().contains("not the expected journal"));
    let mut t = r.clone();
    t.journal.bytes[4] ^= 1;
    assert!(check_receipt(&t, circuit, None).is_err());
    let claim = ReceiptClaim::ok(Digest::from_bytes(circuit), MaybePruned::Pruned(Digest::from(sha256(&j))));
    let fake = Receipt::new(InnerReceipt::Fake(FakeReceipt::new(claim)), j.clone());
    assert!(check_receipt(&fake, circuit, Some(&j)).unwrap_err().to_string().contains("fake"));
}

#[test]
fn a_guest_elf_runs_only_under_its_pinned_image_id() {
    let tt = Guest::trusted_tip();
    let f = std::env::temp_dir().join(format!("guest-{}.bin", std::process::id()));
    std::fs::write(&f, &tt.elf).unwrap();
    let g = Guest::from_file(&f, tt.image).unwrap();
    assert_eq!(g.image, update_image_id_trusted_tip());
    let e = Guest::from_file(&f, release_image_id()).err().unwrap().to_string();
    assert!(e.contains("is not the pinned"), "{e}");
    std::fs::remove_file(&f).unwrap();
    assert!(Guest::embedded_pinned(Guest::trusted_tip(), Some(release_image_id())).is_err());
    assert!(Guest::embedded_pinned(Guest::release(), Some(release_image_id())).is_ok());
}

/// The same update at po2 19 has about twice the segments and the same journal.
#[test]
fn the_segment_size_changes_segments_not_the_journal() {
    let p = prepare(&v4_genesis(), v4_blocks(V4_FIRST, V4_ATTEST)).unwrap();
    let g = Guest::trusted_tip();
    let a = execute_guest(&g, &p, None).unwrap();
    let b = execute_guest(&g, &p, Some(19)).unwrap();
    assert_eq!(a.journal, b.journal);
    assert!(b.segments >= a.segments, "{} vs {}", b.segments, a.segments);
    println!("v040 20..34: {} segments at po2 20, {} at po2 19", a.segments, b.segments);
    assert!(execute_guest(&g, &p, Some(30)).is_err());
}
