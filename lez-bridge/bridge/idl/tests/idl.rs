// SPDX-License-Identifier: MIT OR Apache-2.0
//! The committed IDL is what the program's source generates, and it describes the program's
//! bytes: for every `Instruction`, `AdminOp` and `Effect` variant, every event, the burn notice
//! and every account state, a value built with `bridge_core` and Borsh-encoded by it decodes
//! through the IDL alone, field by field (each field's bytes are the program's encoding of that
//! field), to the last byte, and encodes back to the same bytes; SPEL's own decoder reads them too.
//!
//! The `match`es and `let` patterns below name every variant and every field with no wildcard, so
//! a variant or field added to the program does not compile until it is named here, and
//! `the_idl_has_every_variant_in_the_program_s_order` then fails until the IDL lists it.

#[macro_use]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use borsh::to_vec;
use bridge_core::*;
use bridge_token_core::BurnNotice;
use common::*;
use bridge_core::eth_attest_core::inclusion::{AccountFields, AccountProof, AnchorWitness, StorageProof};
use bridge_core::eth_attest_core::Anchor;
use lee_core::account::AccountId;
use serde_json::json;

fn id(n: u8) -> AccountId {
    AccountId::new([n; 32])
}

fn source() -> AttestSource {
    AttestSource { attest_program: id(0xE7), attest_instance: [0xE1; 32], deposit_root_slot: VAULT_DEPOSIT_ROOT_SLOT }
}

fn path() -> Vec<[u8; 32]> {
    (0..TREE_DEPTH as u8).map(|i| [i; 32]).collect()
}

fn proof() -> StorageProof {
    StorageProof {
        account: AccountProof {
            fields: AccountFields { nonce: 5, balance: [0x0B; 32], storage_root: [0x5B; 32], code_hash: [0xC0; 32] },
            nodes: vec![vec![0xF8; 3], vec![0xF9; 532]],
        },
        value: word(1),
        nodes: vec![vec![0xE2; 33], vec![]],
    }
}

fn word(v: u128) -> [u8; 32] {
    u256(v)
}

/// A block-hash anchor carries its header; a state-root anchor carries none.
fn witness(block: bool) -> AnchorWitness {
    if block {
        AnchorWitness { anchor: Anchor::BlockHash([0xBB; 32]), header_rlp: Some(vec![0xF9; 540]) }
    } else {
        AnchorWitness { anchor: Anchor::StateRoot([0x55; 32]), header_rlp: None }
    }
}

fn token_entry(eth_token: EthAddress, definition: AccountId) -> TokenEntry {
    TokenEntry {
        eth_token,
        definition,
        decimals: 6,
        denoms: vec![100_000_000, 1_000_000_000, 5_000_000_000],
        claims: vec![7, 3, 0],
        burns: vec![2, 1, 0],
        claimed_value: 3_700_000_000,
        burned_value: 1_200_000_000,
        registered: true,
        mint_frozen: false,
        burn_frozen: true,
    }
}

fn config(wound_down: bool) -> Config {
    Config {
        cfg_id: [0xCF; 32],
        vault: [0x11; 20],
        evm_chain_id: 11_155_111,
        lez_chain_id: [0x4C; 32],
        zone_id: [0x5A; 32],
        token_program: id(0x70),
        admin: id(0xAD),
        pending_admin: Some(id(0xAE)),
        freezer: id(0xF2),
        attestor: id(0xA7),
        mint_frozen: true,
        burn_frozen: false,
        tokens: vec![token_entry([0xAA; 20], id(0xDE)), TokenEntry { registered: false, ..token_entry(ETH, id(0xD2)) }],
        root_source: RootSource::Attest(source()),
        sponsor_amount: 25_000_000,
        mint_wound_down: WoundDown(wound_down),
    }
}

/// A new stand-in config, as `Initialize` makes it.
fn new_config() -> Config {
    Config { pending_admin: None, tokens: vec![], root_source: RootSource::StandIn, sponsor_amount: 0, mint_frozen: false, ..config(false) }
}

// ---------------------------------------------------------------------------------------------
// The program's values, one per variant first (in declaration order), then the other shapes of
// their optional and enum fields.

fn admin_ops() -> Vec<AdminOp> {
    vec![
        AdminOp::RegisterToken { eth_token: [0xAA; 20], definition: id(0xDE), decimals: 6, denoms: vec![100_000_000, 1_000_000_000] },
        AdminOp::AddDenomination { eth_token: [0xAA; 20], denom: 5_000_000_000 },
        AdminOp::DeregisterToken { eth_token: [0xDA; 20] },
        AdminOp::Freeze { eth_token: Some([0xAA; 20]), mint: true, burn: false },
        AdminOp::Unfreeze { eth_token: None, mint: false, burn: true },
        AdminOp::SetFreezer { freezer: id(0xF3) },
        AdminOp::SetAttestor { attestor: id(0xA8) },
        AdminOp::ProposeAdmin { next: id(0xAE) },
        AdminOp::AcceptAdmin,
        AdminOp::SetSponsor { amount: MAX_SPONSOR_AMOUNT },
        AdminOp::Freeze { eth_token: None, mint: true, burn: true },
        AdminOp::Unfreeze { eth_token: Some(ETH), mint: true, burn: false },
        AdminOp::RegisterToken { eth_token: ETH, definition: id(0xD2), decimals: 18, denoms: vec![] },
    ]
}

fn instructions() -> Vec<Instruction> {
    let (vault, evm_chain_id, lez_chain_id, zone_id) = ([0x11; 20], 11_155_111, [0x4C; 32], [0x5A; 32]);
    vec![
        Instruction::Init { vault, evm_chain_id, lez_chain_id, zone_id, token_program: id(0x70), freezer: id(0xF2), attestor: id(0xA7) },
        Instruction::Admin(AdminOp::SetSponsor { amount: 25_000_000 }),
        Instruction::AttestRoot { root: [0x77; 32] },
        Instruction::Claim {
            eth_token: [0xAA; 20],
            denom_index: 1,
            denom: 1_000_000_000,
            root: [0x77; 32],
            leaf_index: 9,
            path: path(),
            secret: [0x5E; 32],
            cfg_id: [0xCF; 32],
            recipient_opening: Some([0x0E; 32]),
        },
        Instruction::InitAttested { vault, evm_chain_id, lez_chain_id, zone_id, token_program: id(0x70), freezer: id(0xF2), source: source() },
        Instruction::ClaimAttested {
            eth_token: [0xAA; 20],
            denom_index: 0,
            denom: 100_000_000,
            root: [0x77; 32],
            leaf_index: 4_000_000_000,
            path: path(),
            secret: [0x5E; 32],
            cfg_id: [0xCF; 32],
            source: source(),
            vault,
            evm_chain_id,
            anchor: witness(true),
            proof: proof(),
            recipient_opening: None,
        },
        Instruction::Initialize { admin: id(0xAD), vault, evm_chain_id, lez_chain_id, token_program: id(0x70), freezer: id(0xF2), attestor: id(0xA7) },
        Instruction::InitializeAttested { admin: id(0xAD), vault, evm_chain_id, lez_chain_id, token_program: id(0x70), freezer: id(0xF2), source: source() },
        Instruction::WindDownAttested { cfg_id: [0xCF; 32], source: source(), vault, evm_chain_id, anchor: witness(false), proof: proof() },
        Instruction::AttestWindDown,
        Instruction::Claim {
            eth_token: ETH,
            denom_index: 0,
            denom: 10u128.pow(18),
            root: [0x78; 32],
            leaf_index: 0,
            path: vec![],
            secret: [0x5F; 32],
            cfg_id: [0xCF; 32],
            recipient_opening: None,
        },
        Instruction::ClaimAttested {
            eth_token: [0xAA; 20],
            denom_index: 2,
            denom: 5_000_000_000,
            root: [0x79; 32],
            leaf_index: 1,
            path: path(),
            secret: [0x60; 32],
            cfg_id: [0xCF; 32],
            source: source(),
            vault,
            evm_chain_id,
            anchor: witness(false),
            proof: proof(),
            recipient_opening: Some([0x0F; 32]),
        },
        Instruction::WindDownAttested { cfg_id: [0xCF; 32], source: source(), vault, evm_chain_id, anchor: witness(true), proof: proof() },
    ]
}

fn effects() -> Vec<Effect> {
    let (eth_token, cfg_id) = ([0xAA; 20], [0xCF; 32]);
    vec![
        Effect::Init(new_config()),
        Effect::Admin { by: id(0xAD), op: AdminOp::RegisterToken { eth_token, definition: id(0xDE), decimals: 6, denoms: vec![100_000_000] } },
        Effect::AttestRoot { by: id(0xA7), root: [0x77; 32] },
        Effect::RecordRoot,
        Effect::AssertRoot,
        Effect::SpendClaim,
        Effect::Claim { eth_token, denom_index: 1, denom: 1_000_000_000, to: id(0xA1), cfg_id, one_time: true },
        Effect::ClaimAttested {
            eth_token,
            denom_index: 0,
            denom: 100_000_000,
            to: id(0xB1),
            cfg_id,
            source: source(),
            vault: [0x11; 20],
            evm_chain_id: 11_155_111,
            one_time: false,
        },
        Effect::WindDownAttested { cfg_id, source: source(), vault: [0x11; 20], evm_chain_id: 11_155_111 },
        Effect::AttestWindDown { by: id(0xA7) },
        // A config with tokens, a pending admin and an RFP-021 source, not wound down.
        Effect::Init(config(false)),
        Effect::Admin { by: id(0xAE), op: AdminOp::AcceptAdmin },
    ]
}

// ---------------------------------------------------------------------------------------------
// Each variant's name and fields, as the program's types have them. No wildcard arm: a new
// variant or field does not compile until it is here.

fn message_fields(m: &Message) -> (&'static str, Want) {
    match m {
        Message::Instruction(i) => ("Instruction", pos(i)),
        Message::Effect(e) => ("Effect", pos(e)),
    }
}

fn instruction_fields(i: &Instruction) -> (&'static str, Want) {
    match i {
        Instruction::Init { vault, evm_chain_id, lez_chain_id, zone_id, token_program, freezer, attestor } => {
            ("Init", want![vault, evm_chain_id, lez_chain_id, zone_id, token_program, freezer, attestor])
        }
        Instruction::Admin(op) => ("Admin", pos(op)),
        Instruction::AttestRoot { root } => ("AttestRoot", want![root]),
        Instruction::Claim { eth_token, denom_index, denom, root, leaf_index, path, secret, cfg_id, recipient_opening } => {
            ("Claim", want![eth_token, denom_index, denom, root, leaf_index, path, secret, cfg_id, recipient_opening])
        }
        Instruction::InitAttested { vault, evm_chain_id, lez_chain_id, zone_id, token_program, freezer, source } => {
            ("InitAttested", want![vault, evm_chain_id, lez_chain_id, zone_id, token_program, freezer, source])
        }
        Instruction::ClaimAttested {
            eth_token,
            denom_index,
            denom,
            root,
            leaf_index,
            path,
            secret,
            cfg_id,
            source,
            vault,
            evm_chain_id,
            anchor,
            proof,
            recipient_opening,
        } => (
            "ClaimAttested",
            want![eth_token, denom_index, denom, root, leaf_index, path, secret, cfg_id, source, vault, evm_chain_id, anchor, proof, recipient_opening],
        ),
        Instruction::Initialize { admin, vault, evm_chain_id, lez_chain_id, token_program, freezer, attestor } => {
            ("Initialize", want![admin, vault, evm_chain_id, lez_chain_id, token_program, freezer, attestor])
        }
        Instruction::InitializeAttested { admin, vault, evm_chain_id, lez_chain_id, token_program, freezer, source } => {
            ("InitializeAttested", want![admin, vault, evm_chain_id, lez_chain_id, token_program, freezer, source])
        }
        Instruction::WindDownAttested { cfg_id, source, vault, evm_chain_id, anchor, proof } => {
            ("WindDownAttested", want![cfg_id, source, vault, evm_chain_id, anchor, proof])
        }
        Instruction::AttestWindDown => ("AttestWindDown", vec![]),
    }
}

fn admin_fields(op: &AdminOp) -> (&'static str, Want) {
    match op {
        AdminOp::RegisterToken { eth_token, definition, decimals, denoms } => ("RegisterToken", want![eth_token, definition, decimals, denoms]),
        AdminOp::AddDenomination { eth_token, denom } => ("AddDenomination", want![eth_token, denom]),
        AdminOp::DeregisterToken { eth_token } => ("DeregisterToken", want![eth_token]),
        AdminOp::Freeze { eth_token, mint, burn } => ("Freeze", want![eth_token, mint, burn]),
        AdminOp::Unfreeze { eth_token, mint, burn } => ("Unfreeze", want![eth_token, mint, burn]),
        AdminOp::SetFreezer { freezer } => ("SetFreezer", want![freezer]),
        AdminOp::SetAttestor { attestor } => ("SetAttestor", want![attestor]),
        AdminOp::ProposeAdmin { next } => ("ProposeAdmin", want![next]),
        AdminOp::AcceptAdmin => ("AcceptAdmin", vec![]),
        AdminOp::SetSponsor { amount } => ("SetSponsor", want![amount]),
    }
}

fn effect_fields(e: &Effect) -> (&'static str, Want) {
    match e {
        Effect::Init(config) => ("Init", pos(config)),
        Effect::Admin { by, op } => ("Admin", want![by, op]),
        Effect::AttestRoot { by, root } => ("AttestRoot", want![by, root]),
        Effect::RecordRoot => ("RecordRoot", vec![]),
        Effect::AssertRoot => ("AssertRoot", vec![]),
        Effect::SpendClaim => ("SpendClaim", vec![]),
        Effect::Claim { eth_token, denom_index, denom, to, cfg_id, one_time } => ("Claim", want![eth_token, denom_index, denom, to, cfg_id, one_time]),
        Effect::ClaimAttested { eth_token, denom_index, denom, to, cfg_id, source, vault, evm_chain_id, one_time } => {
            ("ClaimAttested", want![eth_token, denom_index, denom, to, cfg_id, source, vault, evm_chain_id, one_time])
        }
        Effect::WindDownAttested { cfg_id, source, vault, evm_chain_id } => ("WindDownAttested", want![cfg_id, source, vault, evm_chain_id]),
        Effect::AttestWindDown { by } => ("AttestWindDown", want![by]),
    }
}

/// `Config`'s fields before `mint_wound_down`, which the IDL's `Config` leaves out (named here,
/// so a new field does not compile until it is placed).
fn config_fields(c: &Config) -> Want {
    let Config {
        cfg_id,
        vault,
        evm_chain_id,
        lez_chain_id,
        zone_id,
        token_program,
        admin,
        pending_admin,
        freezer,
        attestor,
        mint_frozen,
        burn_frozen,
        tokens,
        root_source,
        sponsor_amount,
        mint_wound_down: _,
    } = c;
    want![cfg_id, vault, evm_chain_id, lez_chain_id, zone_id, token_program, admin, pending_admin, freezer, attestor, mint_frozen, burn_frozen, tokens, root_source, sponsor_amount]
}

fn token_entry_fields(t: &TokenEntry) -> Want {
    let TokenEntry { eth_token, definition, decimals, denoms, claims, burns, claimed_value, burned_value, registered, mint_frozen, burn_frozen } = t;
    want![eth_token, definition, decimals, denoms, claims, burns, claimed_value, burned_value, registered, mint_frozen, burn_frozen]
}

fn root_source_fields(s: &RootSource) -> (&'static str, Want) {
    match s {
        RootSource::StandIn => ("StandIn", vec![]),
        RootSource::Attest(a) => ("Attest", pos(a)),
    }
}

// ---------------------------------------------------------------------------------------------

/// Every value of `samples` decodes field by field as its variant of the IDL enum `name`, and the
/// samples cover every variant the IDL declares, each at the tag the program encodes it with.
fn every_variant<T: borsh::BorshSerialize>(name: &str, samples: &[T], fields: impl Fn(&T) -> (&'static str, Want)) {
    let mut seen = BTreeMap::new();
    for s in samples {
        let bytes = to_vec(s).unwrap();
        let (variant, want) = fields(s);
        check_variant(name, &bytes, variant, &want);
        seen.insert(bytes[0] as usize, variant);
    }
    let declared: Vec<&str> = list(&def(name)["variants"]).iter().map(|v| v["name"].as_str().unwrap()).collect();
    let tags: Vec<usize> = seen.keys().copied().collect();
    assert_eq!(tags, (0..declared.len()).collect::<Vec<_>>(), "{name}: one sample for each of the IDL's variants {declared:?}");
    assert_eq!(seen.into_values().collect::<Vec<_>>(), declared, "{name}: the IDL's variants, in tag order, are the program's");
}

#[test]
fn the_idl_has_every_variant_in_the_program_s_order() {
    every_variant("AdminOp", &admin_ops(), admin_fields);
    every_variant("Instruction", &instructions(), instruction_fields);
    every_variant("Effect", &effects(), effect_fields);
    every_variant("RootSource", &[RootSource::StandIn, RootSource::Attest(source())], root_source_fields);
    let names: Vec<(&str, u64)> = list(&idl()["messages"]).iter().map(|m| (m["name"].as_str().unwrap(), m["tag"].as_u64().unwrap())).collect();
    assert_eq!(names, [("Instruction", 0), ("Effect", 1)], "the messages are the program's Message enum");
    for m in [Message::Instruction(Instruction::AttestWindDown), Message::Effect(Effect::RecordRoot)] {
        let (name, want) = message_fields(&m);
        let bytes = to_vec(&m).unwrap();
        assert_eq!(message(&bytes).0, name);
        assert_eq!(want[0].1, bytes[1..], "{name}: one field, the inner enum");
    }
}

#[test]
fn every_instruction_decodes_field_by_field_as_a_message() {
    for i in instructions() {
        let (variant, _) = instruction_fields(&i);
        let m = Message::Instruction(i.clone());
        let (name, v) = message(&to_vec(&m).unwrap());
        assert_eq!((name.as_str(), v["0"]["variant"].as_str().unwrap()), ("Instruction", variant));
        if let Instruction::Admin(op) = &i {
            let (op_name, want) = admin_fields(op);
            check_variant("AdminOp", &to_vec(op).unwrap(), op_name, &want);
        }
    }
    for op in admin_ops() {
        let (op_name, _) = admin_fields(&op);
        let (_, v) = message(&to_vec(&Message::Instruction(Instruction::Admin(op))).unwrap());
        assert_eq!(v["0"]["fields"]["0"]["variant"], op_name);
    }
}

#[test]
fn every_effect_decodes_field_by_field_as_a_message() {
    for e in effects() {
        let (variant, _) = effect_fields(&e);
        let (name, v) = message(&to_vec(&Message::Effect(e.clone())).unwrap());
        assert_eq!((name.as_str(), v["0"]["variant"].as_str().unwrap()), ("Effect", variant));
        if let Effect::Init(c) = &e {
            check_struct("Config", &to_vec(c).unwrap(), &config_fields(c));
        }
    }
}

#[test]
fn the_config_decodes_as_config_until_it_winds_down_then_as_wound_down_config() {
    for c in [new_config(), config(false)] {
        let bytes = to_vec(&c).unwrap();
        check_struct("Config", &bytes, &config_fields(&c));
        for t in &c.tokens {
            check_struct("TokenEntry", &to_vec(t).unwrap(), &token_entry_fields(t));
        }
        let (variant, want) = root_source_fields(&c.root_source);
        check_variant("RootSource", &to_vec(&c.root_source).unwrap(), variant, &want);
    }
    // Wound down: the same bytes and one more, 1. The program reads both forms back.
    let down = config(true);
    let bytes = to_vec(&down).unwrap();
    let up = to_vec(&config(false)).unwrap();
    assert_eq!((&bytes[..up.len()], &bytes[up.len()..]), (&up[..], &[1u8][..]));
    check_struct("WoundDownConfig", &bytes, &vec![("config", up.clone()), ("mint_wound_down", vec![1])]);
    check_struct("Config", &bytes[..up.len()], &config_fields(&down));
    assert_eq!(borsh::from_slice::<Config>(&bytes).unwrap(), down);
    assert_eq!(borsh::from_slice::<Config>(&up).unwrap(), config(false));
    let v = round_trip(&json!({"defined": "WoundDownConfig"}), &bytes);
    assert_eq!(v["mint_wound_down"]["bool"], "01");
    assert_eq!(idl()["state_types"], json!(lez_bridge_idl::STATE_TYPES));
}

#[test]
fn the_attestation_types_decode() {
    let s = source();
    let AttestSource { attest_program, attest_instance, deposit_root_slot } = &s;
    check_struct("AttestSource", &to_vec(&s).unwrap(), &want![attest_program, attest_instance, deposit_root_slot]);
    for block in [true, false] {
        let w = witness(block);
        let AnchorWitness { anchor, header_rlp } = &w;
        check_struct("AnchorWitness", &to_vec(&w).unwrap(), &want![anchor, header_rlp]);
        let tag = to_vec(anchor).unwrap()[0];
        assert_eq!(def("Anchor")["variants"][tag as usize]["name"], if block { "BlockHash" } else { "StateRoot" });
    }
    let p = proof();
    let StorageProof { account, value, nodes } = &p;
    check_struct("StorageProof", &to_vec(&p).unwrap(), &want![account, value, nodes]);
    let AccountProof { fields, nodes } = account;
    check_struct("AccountProof", &to_vec(account).unwrap(), &want![fields, nodes]);
    let AccountFields { nonce, balance, storage_root, code_hash } = fields;
    check_struct("AccountFields", &to_vec(fields).unwrap(), &want![nonce, balance, storage_root, code_hash]);
}

#[test]
fn every_event_decodes_field_by_field_under_the_program_s_selector() {
    let (root_recorded, wound, claimed, exited) = (
        RootRecorded { root: [0x77; 32] },
        MintWoundDown { cfg_id: [0xCF; 32] },
        Claimed { eth_token: [0xAA; 20], denom_index: 2 },
        Exited { eth_token: [0xAA; 20], denom_index: 1, exit_commitment: [0xEC; 32] },
    );
    let RootRecorded { root } = &root_recorded;
    check_struct("RootRecorded", &to_vec(&root_recorded).unwrap(), &want![root]);
    let MintWoundDown { cfg_id } = &wound;
    check_struct("MintWoundDown", &to_vec(&wound).unwrap(), &want![cfg_id]);
    let Claimed { eth_token, denom_index } = &claimed;
    check_struct("Claimed", &to_vec(&claimed).unwrap(), &want![eth_token, denom_index]);
    let Exited { eth_token, denom_index, exit_commitment } = &exited;
    check_struct("Exited", &to_vec(&exited).unwrap(), &want![eth_token, denom_index, exit_commitment]);
    // bridge/src/lib.rs: selector(name) = sha256(&[b"rfp022_bridge::", name])[..8]
    let events: Vec<(&str, &str)> = list(&idl()["events"]).iter().map(|e| (e["name"].as_str().unwrap(), e["selector"].as_str().unwrap())).collect();
    let want: Vec<(&str, String)> = ["RootRecorded", "MintWoundDown", "Claimed", "Exited"].iter().map(|n| (*n, hex(&sha256(&[b"rfp022_bridge::", n.as_bytes()])[..8]))).collect();
    assert_eq!(events.iter().map(|(n, s)| (*n, s.to_string())).collect::<Vec<_>>(), want);
    for e in list(&idl()["events"]) {
        assert_eq!(e["type"]["defined"], e["name"], "each event's payload is the struct of its name");
    }
    assert_eq!(idl()["name"], "rfp022_bridge");
}

#[test]
fn the_burn_notice_and_the_pda_mark_decode() {
    let n = BurnNotice { definition: id(0xDE), amount: 1_000_000_000, memo: [0xEC; 32] };
    let BurnNotice { definition, amount, memo } = &n;
    let _: &u128 = amount; // lee_core's Balance, which the IDL calls u128
    check_struct("BurnNotice", &to_vec(&n).unwrap(), &want![definition, amount, memo]);
    let inbound = &idl()["x-rfp022"]["inbound"][0];
    assert_eq!((&inbound["type"], &inbound["to"]), (&json!({"defined": "BurnNotice"}), &json!("config")));
    let _: u128 = MAX_SPONSOR_AMOUNT; // bridge_core's Balance too
    // A recorded root or spent nullifier PDA holds the one byte 1 (tests/program.rs sees the
    // program write it).
    let v = round_trip(&json!({"defined": "Mark"}), &[1]);
    assert_eq!(v, json!({"0": {"u8": "01"}}));
}

#[test]
fn the_variant_docs_and_the_retired_inits_are_the_program_s() {
    let x = &idl()["x-rfp022"];
    // Format 2's variants carry no docs (SPEL's IdlEnumVariant has none): x-rfp022 does.
    let docs = x["variant_docs"].as_object().expect("variant_docs");
    let mut all = BTreeSet::new();
    for e in lez_bridge_idl::DOCUMENTED_ENUMS {
        for v in list(&def(e)["variants"]) {
            assert!(v.get("docs").is_none(), "{e}: format 2 has variant docs after all");
            all.insert(format!("{e}::{}", v["name"].as_str().unwrap()));
        }
    }
    assert!(docs.keys().all(|k| all.contains(k)), "every documented variant is an IDL variant");
    assert!(docs["Effect::Claim"].as_str().unwrap().starts_with("To the config PDA"));
    assert!(docs["Effect::SpendClaim"].as_str().unwrap().starts_with("To a nullifier PDA"));
    assert!(docs["Instruction::Init"].as_str().unwrap().starts_with("RETIRED (refused)"));
    assert_eq!(x["retired"]["variants"], json!(["Instruction::Init", "Instruction::InitAttested"]));
}

#[test]
fn the_pda_seeds_are_the_program_s() {
    let x = &idl()["x-rfp022"];
    assert_eq!(x["pda"], "SHA256(\"/LEE/v0.2/AccountId/PDA/\" ‖ 8 zero bytes ‖ program ‖ seed) (lee_core v0.4.1 AccountId::for_public_pda)");
    let pda = |program: &AccountId, seed: &[u8; 32]| AccountId::new(sha256(&[b"/LEE/v0.2/AccountId/PDA/", &[0; 8], program.value(), seed]));
    let actor = |k: &str| list(&x["actors"]).iter().find(|a| a["account"] == k).unwrap_or_else(|| panic!("no {k} actor"));
    let text = |a: &serde_json::Value, k: &str| a[k].as_str().unwrap_or_else(|| panic!("{k}")).as_bytes().to_vec();
    for program in [id(0xB0), id(0x01)] {
        let seed: [u8; 32] = text(actor("config"), "seed_bytes").try_into().expect("32 bytes");
        assert_eq!(pda(&program, &seed), config_address(&program));
        let root = [0x77; 32];
        assert_eq!(pda(&program, &sha256(&[&text(actor("root"), "seed_domain"), &root])), root_address(&program, &root));
        let (k, dest, token, denom) = ([0x5E; 32], id(0xA1), [0xAA; 20], 100_000_000);
        let nf = sha256(&[&text(actor("nullifier"), "nullifier_domain"), &k, dest.value(), &token, &u256(denom)]);
        assert_eq!(nf, claim_nullifier(&k, &dest, &token, denom));
        assert_eq!(pda(&program, &sha256(&[&text(actor("nullifier"), "seed_domain"), &nf])), nullifier_address(&program, &nf));
    }
    for a in list(&x["actors"]) {
        for s in list(&a["state"]) {
            let name = s["defined"].as_str().unwrap();
            def(name);
            assert!(list(&idl()["state_types"]).iter().any(|t| t == name), "{name} is a state type");
        }
    }
}

#[test]
fn the_committed_idl_is_what_the_source_generates() {
    let bridge = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let scratch = std::env::temp_dir().join(format!("lez-bridge-idl-test-{}", std::process::id()));
    let text = lez_bridge_idl::generate(&bridge, &scratch);
    let _ = std::fs::remove_dir_all(&scratch);
    assert!(text.unwrap() == artifact(), "lez-bridge/bridge/artifacts/lez_bridge-idl.json is out of date: run `bash .job/tests.sh gen` (lez-bridge-idl --out …)");
    // SPEL's own reader takes it.
    let parsed = spel();
    assert_eq!(parsed.name, "rfp022_bridge");
    assert_eq!(parsed.messages.iter().map(|m| (m.name.as_str(), m.tag)).collect::<Vec<_>>(), [("Instruction", 0), ("Effect", 1)]);
    assert_eq!(parsed.state_types, lez_bridge_idl::STATE_TYPES);
    assert_eq!(parsed.events.len(), 4);
    assert!(!artifact().contains(env!("CARGO_MANIFEST_DIR")), "no local path in the artifact");
}

/// The generator on a copy of the workspace whose `bridge/src/lib.rs` is `edit` of the real one
/// (the dependencies are links to the real crates).
fn generate_edited(tag: &str, edit: impl Fn(&str) -> String) -> Result<String, String> {
    let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let tmp = std::env::temp_dir().join(format!("lez-bridge-idl-guard-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("bridge/src")).unwrap();
    std::fs::copy(real.join("Cargo.toml"), tmp.join("Cargo.toml")).unwrap();
    std::fs::copy(real.join("bridge/Cargo.toml"), tmp.join("bridge/Cargo.toml")).unwrap();
    std::os::unix::fs::symlink(real.join("token"), tmp.join("token")).unwrap();
    std::os::unix::fs::symlink(real.join("attest"), tmp.join("attest")).unwrap();
    let src = std::fs::read_to_string(real.join("bridge/src/lib.rs")).unwrap();
    std::fs::write(tmp.join("bridge/src/lib.rs"), edit(&src)).unwrap();
    let out = lez_bridge_idl::generate(&tmp.join("bridge"), &tmp.join("scratch"));
    let _ = std::fs::remove_dir_all(&tmp);
    out
}

#[test]
fn the_rewrites_refuse_a_changed_program() {
    // Unchanged, the copy generates the artifact.
    assert!(generate_edited("same", str::to_owned).unwrap() == artifact());
    let refused = |tag: &str, edit: &dyn Fn(&str) -> String, why: &str| {
        let err = generate_edited(tag, edit).expect_err(tag);
        assert!(err.contains(why), "{tag}: {err}");
    };
    let flag = "    pub mint_wound_down: WoundDown,\n}";
    refused("field-after-flag", &|s| s.replace(flag, "    pub mint_wound_down: WoundDown,\n    pub later: u8,\n}"), "no longer the last field");
    refused("flag-encoding", &|s| s.replace("if self.0 { writer.write_all(&[1]) } else { Ok(()) }", "writer.write_all(&[u8::from(self.0)])"), "wind-down flag changed");
    refused("flag-elsewhere", &|s| s.replace("    pub burn_frozen: bool,\n}", "    pub burn_frozen: bool,\n    pub paused: WoundDown,\n}"), "still holds a WoundDown");
    refused("mark", &|s| s.replace("const MARK: [u8; 1] = [1];", "const MARK: [u8; 1] = [2];"), "PDA marker changed");
    refused("balance-import", &|s| s.replace("account::{AccountId, Actor, ActorState, Balance},", "account::{AccountId, Actor, ActorState, Balance as Amount},"), "Balance alias");
    refused(
        "new-event",
        &|s| format!("{s}\npub struct Paused {{\n    pub at: u64,\n}}\n\nfn paused() -> ProgramEvent {{\n    event(\"Paused\", &Paused {{ at: 1 }})\n}}\n"),
        "describe every event",
    );
    refused("event-by-variable", &|s| s.replace("event(\"Exited\", &ev)", "event(EXITED, &ev)"), "string literal");
    refused(
        "retired-doc",
        &|s| s.replace("    /// Stand-in attestation: record a vault deposit root. Only the configured attestor.", "    /// RETIRED (refused): no more stand-in roots."),
        "review x-rfp022.retired",
    );
    // A changed namespace is no refusal, but every selector changes with it.
    let renamed = generate_edited("namespace", &|s: &str| s.replace("b\"rfp022_bridge::\"", "b\"rfp022_bridge_v2::\"")).unwrap();
    assert!(renamed.contains("\"name\": \"rfp022_bridge_v2\"") && renamed != artifact());
}

#[test]
fn the_generator_is_spel_v0_8_1_on_lez_v0_4_1() {
    let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock")).unwrap();
    let spel = format!("source = \"git+https://github.com/logos-co/spel.git?tag={}#{}\"", lez_bridge_idl::SPEL_TAG, lez_bridge_idl::SPEL_COMMIT);
    assert!(lock.contains(&spel), "Cargo.lock pins {spel}");
    assert!(lock.contains("logos-execution-zone.git?tag=v0.4.1#347821138182b9daf09b5a8472ef003d959f51b2"), "LEZ v0.4.1");
    assert!(idl()["x-rfp022"]["generated_by"].as_str().unwrap().contains(lez_bridge_idl::SPEL_COMMIT));
}
