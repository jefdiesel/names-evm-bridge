// SPDX-License-Identifier: MIT OR Apache-2.0
//! The bytes the program itself produces decode through the IDL. `bridge_core::handle` (the
//! guest's whole entry point) runs natively over two small deployments, a stand-in one and an
//! RFP-021 one with real Merkle-Patricia storage proofs (eth_attest_core's testkit), and every
//! message it sends to its own actors, every state it writes and every event it emits is decoded
//! through the IDL alone and through SPEL's decoder: the effects of every instruction, every
//! admin op, the root and nullifier marks, the config before and after the wind-down, and the
//! burn notice's `Exited`. Each event is found by its selector, and was emitted on a delivery
//! `x-rfp022.events` names.
//!
//! Messages to other programs (the token program's `MintBy`, the float's native transfer, the
//! attestation program's `AssertAnchor` and `AssertInstance`) are not delivered: they are those
//! programs' messages. Grants are LEZ's for the cases used: the signer's own actor, and a PDA of
//! this program reached by its own actor with the PDA's seed.

#[macro_use]
mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};

use borsh::to_vec;
use bridge_core::eth_attest_core::inclusion::{keccak, mapping_slot, word, AnchorWitness};
use bridge_core::eth_attest_core::testkit::{header_rlp, SynthAccount, SynthState};
use bridge_core::eth_attest_core::Anchor;
use bridge_core::*;
use bridge_token_core::BurnNotice;
use common::*;
use lee_core::account::{AccountId, Actor, ActorState};
use lee_core::program::{PdaSeed, ProgramEvent, ReceiveInput};
use serde_json::{json, Value};

fn id(n: u8) -> AccountId {
    AccountId::new([n; 32])
}

const EVM: u64 = 11_155_111;
const VAULT: EthAddress = [0x11; 20];
const USDC: EthAddress = [0xAA; 20];
const DAI: EthAddress = [0xDA; 20];

/// The program's actors' states and what the run saw.
#[derive(Default)]
struct Run {
    program: Option<AccountId>,
    states: BTreeMap<Actor, Vec<u8>>,
    /// Deliveries, as the IDL names them (`Effect::Claim`, `AdminOp::Freeze`, `BurnNotice`).
    delivered: BTreeSet<String>,
    /// The IDL type each written state decoded as.
    state_types: BTreeSet<&'static str>,
    /// (event, the delivery it was emitted on).
    events: BTreeSet<(String, String)>,
    /// Messages to other programs, not delivered.
    outside: usize,
}

impl Run {
    fn program(&self) -> AccountId {
        self.program.expect("a program")
    }

    fn config(&self) -> Config {
        let program = self.program();
        borsh::from_slice(&self.states[&Actor::new(config_address(&program), program)]).expect("the config decodes")
    }

    /// One transaction: `signer` sends `m` to its own actor of the program.
    fn tx(&mut self, signer: AccountId, m: Instruction) {
        let to = Actor::new(signer, self.program());
        self.deliver(None, to, to_vec(&Message::Instruction(m)).unwrap(), &BTreeSet::new(), signer);
    }

    fn admin(&mut self, signer: AccountId, op: AdminOp) {
        self.tx(signer, Instruction::Admin(op));
    }

    /// What the token program's `BurnWithNotice` sends the config.
    fn notice(&mut self, token_program: AccountId, notice: &BurnNotice) {
        let program = self.program();
        let to = Actor::new(config_address(&program), program);
        self.deliver(Some(Actor::new(notice.definition, token_program)), to, to_vec(notice).unwrap(), &BTreeSet::new(), id(0));
    }

    fn input(&self, from: Option<Actor>, to: Actor, message: Vec<u8>, seeds: &BTreeSet<PdaSeed>, signer: AccountId) -> ReceiveInput {
        let seeded = from.is_some_and(|f| f.program_account_id == to.program_account_id)
            && seeds.iter().any(|s| AccountId::for_public_pda(&to.program_account_id, s) == to.account_id);
        ReceiveInput {
            receiver: to,
            from,
            grants: (signer == to.account_id || seeded).then_some(to).into_iter().collect(),
            pre_state: ActorState::from(self.states.get(&to).cloned().unwrap_or_default()),
            message,
        }
    }

    fn deliver(&mut self, from: Option<Actor>, to: Actor, message: Vec<u8>, seeds: &BTreeSet<PdaSeed>, signer: AccountId) {
        assert_eq!(to.program_account_id, self.program());
        let during = self.name(from, &message);
        let input = self.input(from, to, message, seeds, signer);
        let response = bridge_core::handle(&input);
        if let Some(post) = response.post_state {
            let bytes = post.into_inner();
            self.check_state(to, &bytes);
            self.states.insert(to, bytes);
        }
        for e in &response.events {
            self.check_event(e, &during);
        }
        for m in response.sync_messages {
            if m.to.program_account_id == self.program() {
                self.deliver(Some(to), m.to, m.message, &m.pda_seeds, signer);
            } else {
                self.outside += 1;
            }
        }
        assert!(response.async_messages.iter().all(|m| m.to.program_account_id != self.program()), "the program sends itself no async message");
        self.outside += response.async_messages.len();
    }

    /// What `message` is, through the IDL: a `Message` by its tag, or (from another program) a
    /// `BurnNotice`. Records it, and the admin op inside it.
    fn name(&mut self, from: Option<Actor>, bytes: &[u8]) -> String {
        if from.is_some_and(|f| f.program_account_id != self.program()) {
            round_trip(&json!({"defined": "BurnNotice"}), bytes);
            self.delivered.insert("BurnNotice".into());
            return "BurnNotice".into();
        }
        let (name, v) = message(bytes);
        let inner = &v["0"];
        let label = format!("{name}::{}", inner["variant"].as_str().unwrap());
        let op = match label.as_str() {
            "Instruction::Admin" => Some(&inner["fields"]["0"]),
            "Effect::Admin" => Some(&inner["fields"]["op"]),
            _ => None,
        };
        if let Some(op) = op {
            self.delivered.insert(format!("AdminOp::{}", op["variant"].as_str().unwrap()));
        }
        self.delivered.insert(label.clone());
        label
    }

    /// The config is a `Config` until it winds down, then a `WoundDownConfig`; a root or
    /// nullifier PDA holds a `Mark`.
    fn check_state(&mut self, at: Actor, bytes: &[u8]) {
        if at.account_id == config_address(&at.program_account_id) {
            let c: Config = borsh::from_slice(bytes).expect("the program's config decodes");
            let ty = if c.mint_wound_down.0 { "WoundDownConfig" } else { "Config" };
            let v = round_trip(&json!({"defined": ty}), bytes);
            let fields = if ty == "Config" { &v } else { &v["config"] };
            assert_eq!(fields["cfg_id"].as_array().unwrap().len(), 32);
            assert_eq!(fields["tokens"].as_array().unwrap().len(), c.tokens.len());
            self.state_types.insert(ty);
        } else {
            assert_eq!(round_trip(&json!({"defined": "Mark"}), bytes), json!({"0": {"u8": "01"}}));
            self.state_types.insert("Mark");
        }
    }

    /// The event is the IDL event of its selector, its data decodes as that event's type, and it
    /// was emitted on a delivery `x-rfp022.events` names for it.
    fn check_event(&mut self, e: &ProgramEvent, during: &str) {
        let selector = hex(&e.selector);
        let ev = list(&idl()["events"]).iter().find(|x| x["selector"] == selector.as_str()).unwrap_or_else(|| panic!("event selector {selector} is not in the IDL"));
        round_trip(&ev["type"], &e.data);
        let name = ev["name"].as_str().unwrap();
        let x = list(&idl()["x-rfp022"]["events"]).iter().find(|x| x["name"] == name).unwrap_or_else(|| panic!("{name} not in x-rfp022.events"));
        assert!(list(&x["on"]).iter().any(|d| d == during), "{name} was emitted on {during}, which x-rfp022.events does not name");
        assert_eq!(x["emitted_by"], "config");
        self.events.insert((name.to_owned(), during.to_owned()));
    }
}

fn leaves(cfg: &[u8; 32], deposits: &[([u8; 32], AccountId, u128)]) -> Vec<[u8; 32]> {
    deposits.iter().map(|(k, dest, d)| deposit_leaf(cfg, &USDC, *d, &deposit_commitment(k, dest, &USDC, *d, cfg))).collect()
}

/// A stand-in deployment: init, every admin op, a recorded root, two claims (one to a sponsored
/// one-time recipient), a burn notice, the wind-down.
fn stand_in(r: &mut Run) {
    let (bridge, token) = (id(0xB0), id(0x70));
    let (admin, admin2, freezer, attestor, attestor2) = (id(0xAD), id(0xAE), id(0xF2), id(0xA7), id(0xA8));
    let (alice, bob, def, def2) = (id(0xA1), id(0xB1), id(0xDE), id(0xD2));
    r.program = Some(bridge);
    r.tx(bridge, Instruction::Initialize { admin, vault: VAULT, evm_chain_id: EVM, lez_chain_id: [0x4C; 32], token_program: token, freezer, attestor });
    let cfg = r.config().cfg_id;
    r.admin(admin, AdminOp::RegisterToken { eth_token: USDC, definition: def, decimals: 6, denoms: vec![100_000_000, 1_000_000_000] });
    r.admin(admin, AdminOp::AddDenomination { eth_token: USDC, denom: 5_000_000_000 });
    r.admin(admin, AdminOp::RegisterToken { eth_token: DAI, definition: def2, decimals: 18, denoms: vec![10u128.pow(18)] });
    r.admin(admin, AdminOp::DeregisterToken { eth_token: DAI });
    r.admin(freezer, AdminOp::Freeze { eth_token: Some(USDC), mint: true, burn: true });
    r.admin(admin, AdminOp::Unfreeze { eth_token: Some(USDC), mint: true, burn: true });
    r.admin(freezer, AdminOp::Freeze { eth_token: None, mint: true, burn: false });
    r.admin(admin, AdminOp::Unfreeze { eth_token: None, mint: true, burn: false });
    r.admin(admin, AdminOp::SetFreezer { freezer: id(0xF3) });
    r.admin(admin, AdminOp::SetAttestor { attestor: attestor2 });
    r.admin(admin, AdminOp::ProposeAdmin { next: admin2 });
    r.admin(admin2, AdminOp::AcceptAdmin);
    r.admin(admin2, AdminOp::SetSponsor { amount: 25_000_000 });
    let (ka, kb) = ([0x1A; 32], [0x1B; 32]);
    let ls = leaves(&cfg, &[(ka, alice, 100_000_000), (kb, bob, 1_000_000_000)]);
    let root = merkle_root(&ls[0], 0, &merkle_path(&ls, 0));
    r.tx(attestor2, Instruction::AttestRoot { root });
    let claim = |k: [u8; 32], i: usize, denom: u128, recipient_opening| Instruction::Claim {
        eth_token: USDC,
        denom_index: i as u32,
        denom,
        root,
        leaf_index: i as u64,
        path: merkle_path(&ls, i),
        secret: k,
        cfg_id: cfg,
        recipient_opening,
    };
    r.tx(alice, claim(ka, 0, 100_000_000, None));
    r.tx(bob, claim(kb, 1, 1_000_000_000, Some(recipient_opening(&kb))));
    let memo = exit_commitment(&[0x2A; 32], &[0xEE; 20], &USDC, 100_000_000, 0, &cfg);
    r.notice(token, &BurnNotice { definition: def, amount: 100_000_000, memo });
    r.tx(attestor2, Instruction::AttestWindDown);
    assert!(r.config().mint_wound_down.0);
}

/// An RFP-021 deployment: init, a token, two claims proven against the vault's storage under a
/// state-root and a block-hash anchor, the proven wind-down.
fn attested(r: &mut Run) {
    let (bridge, token, admin) = (id(0xB2), id(0x70), id(0xAD));
    let (alice, bob, carol) = (id(0xA1), id(0xB1), id(0xC1));
    let source = AttestSource { attest_program: id(0xE7), attest_instance: [0xE1; 32], deposit_root_slot: VAULT_DEPOSIT_ROOT_SLOT };
    r.program = Some(bridge);
    r.tx(bridge, Instruction::InitializeAttested { admin, vault: VAULT, evm_chain_id: EVM, lez_chain_id: [0x4C; 32], token_program: token, freezer: id(0xF2), source });
    let cfg = r.config().cfg_id;
    r.admin(admin, AdminOp::RegisterToken { eth_token: USDC, definition: id(0xDE), decimals: 6, denoms: vec![100_000_000, 1_000_000_000] });
    let (ka, kb) = ([0x2A; 32], [0x2B; 32]);
    let ls = leaves(&cfg, &[(ka, alice, 100_000_000), (kb, bob, 1_000_000_000)]);
    let root = merkle_root(&ls[0], 0, &merkle_path(&ls, 0));
    let slot = mapping_slot(&root, VAULT_DEPOSIT_ROOT_SLOT);
    let state = SynthState {
        accounts: vec![SynthAccount::new(VAULT).with(slot, word(1)).with(VAULT_WIND_DOWN_SLOT, word(1)).with(word(0), word(0xAD)), SynthAccount::new([0x21; 20])],
    };
    let header = header_rlp(state.state_root(), [0; 32], 12_000_000, 0);
    let by_state_root = AnchorWitness { anchor: Anchor::StateRoot(state.state_root()), header_rlp: None };
    let by_block_hash = AnchorWitness { anchor: Anchor::BlockHash(keccak(&header)), header_rlp: Some(header) };
    let claim = |k: [u8; 32], i: usize, denom: u128, anchor: AnchorWitness, recipient_opening| Instruction::ClaimAttested {
        eth_token: USDC,
        denom_index: i as u32,
        denom,
        root,
        leaf_index: i as u64,
        path: merkle_path(&ls, i),
        secret: k,
        cfg_id: cfg,
        source,
        vault: VAULT,
        evm_chain_id: EVM,
        anchor,
        proof: state.storage_proof(&VAULT, &slot),
        recipient_opening,
    };
    r.tx(alice, claim(ka, 0, 100_000_000, by_state_root.clone(), None));
    r.tx(bob, claim(kb, 1, 1_000_000_000, by_block_hash, Some(recipient_opening(&kb))));
    r.tx(
        carol,
        Instruction::WindDownAttested { cfg_id: cfg, source, vault: VAULT, evm_chain_id: EVM, anchor: by_state_root, proof: state.storage_proof(&VAULT, &VAULT_WIND_DOWN_SLOT) },
    );
    assert!(r.config().mint_wound_down.0);
}

fn variants(name: &str) -> BTreeSet<String> {
    list(&def(name)["variants"]).iter().map(|v| format!("{name}::{}", v["name"].as_str().unwrap())).collect()
}

#[test]
fn the_program_s_own_messages_states_and_events_decode_through_the_idl() {
    let mut r = Run::default();
    stand_in(&mut r);
    attested(&mut r);

    // Every Effect, every AdminOp, and every Instruction but the two retired ones, as the program
    // took them; the burn notice.
    let mut want: BTreeSet<String> = variants("Effect").into_iter().chain(variants("AdminOp")).chain(variants("Instruction")).collect();
    for r in list(&idl()["x-rfp022"]["retired"]["variants"]) {
        assert!(want.remove(r.as_str().unwrap()), "{r} is an Instruction");
    }
    want.insert("BurnNotice".into());
    assert_eq!(r.delivered, want, "deliveries the run made");

    // Every state type, and every event on every delivery x-rfp022 names for it.
    assert_eq!(r.state_types, lez_bridge_idl::STATE_TYPES.into_iter().collect());
    let mut on = BTreeSet::new();
    for x in list(&idl()["x-rfp022"]["events"]) {
        for d in list(&x["on"]) {
            on.insert((x["name"].as_str().unwrap().to_owned(), d.as_str().unwrap().to_owned()));
        }
    }
    assert_eq!(r.events, on, "events emitted, and on what");
    assert!(r.outside >= 8, "mints, the float's transfers and the attestation asserts went to other programs");
}

#[test]
fn the_retired_inits_decode_and_the_program_refuses_them() {
    let bridge = id(0xB0);
    for i in [
        Instruction::Init { vault: VAULT, evm_chain_id: EVM, lez_chain_id: [0x4C; 32], zone_id: [0x5A; 32], token_program: id(0x70), freezer: id(0xF2), attestor: id(0xA7) },
        Instruction::InitAttested {
            vault: VAULT,
            evm_chain_id: EVM,
            lez_chain_id: [0x4C; 32],
            zone_id: [0x5A; 32],
            token_program: id(0x70),
            freezer: id(0xF2),
            source: AttestSource { attest_program: id(0xE7), attest_instance: [0xE1; 32], deposit_root_slot: VAULT_DEPOSIT_ROOT_SLOT },
        },
    ] {
        let bytes = to_vec(&Message::Instruction(i)).unwrap();
        let (_, v): (String, Value) = message(&bytes);
        let name = format!("Instruction::{}", v["0"]["variant"].as_str().unwrap());
        assert!(list(&idl()["x-rfp022"]["retired"]["variants"]).iter().any(|r| *r == name.as_str()), "{name} is listed retired");
        let to = Actor::new(bridge, bridge);
        let input = ReceiveInput { receiver: to, from: None, grants: [to].into_iter().collect(), pre_state: ActorState::from(Vec::new()), message: bytes };
        let refused = catch_unwind(AssertUnwindSafe(|| bridge_core::handle(&input)));
        let text = refused.err().and_then(|e| e.downcast_ref::<String>().cloned()).unwrap_or_default();
        assert_eq!(text, INIT_RETIRED);
    }
}
