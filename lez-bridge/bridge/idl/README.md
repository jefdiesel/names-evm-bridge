# lez_bridge_idl: the LEZ bridge program's SPEL IDL

RFP-022 Usability #4: "Provide an IDL for the LEZ bridge program using the SPEL framework."

`../artifacts/lez_bridge-idl.json` is the IDL of the bridge program (`lez-bridge/bridge`, crate
`bridge_core`, run by the guest `methods/bridge_guest`) in SPEL's IDL format 2 for actor
programs. SPEL's own generator, `spel_framework_core::idl_gen::generate_idl` from **SPEL v0.8.1**
(commit `2258072f`, which pins LEZ v0.4.1, the LEZ this program targets), wrote it by reading the
program's source. This crate runs that generator; it is its own Cargo workspace, and neither the
program nor its guest links anything from it.

## What the IDL holds

| part | contents |
| --- | --- |
| `name` | `rfp022_bridge`: the namespace the program hashes for event selectors (`fn selector` in `bridge/src/lib.rs`) |
| `messages` | the program's `Message` enum, so each message's first byte is its real tag: `Instruction` (tag 0, sent by a transaction to the signer's own actor) and `Effect` (tag 1, sent only between the program's own actors). The types cover all 10 `Instruction` variants, all 10 `AdminOp` variants and all 10 `Effect` variants, with every field and the fields' doc comments. Format 2 has no docs on variants; see `x-rfp022.variant_docs`. |
| `state_types` | `Config`, `WoundDownConfig`, `Mark`: the untagged states the program writes (see below) |
| `events` | `RootRecorded`, `MintWoundDown`, `Claimed`, `Exited`, with selector `sha256("rfp022_bridge::" ‖ name)[..8]` and the payload struct of the same name |
| `types` | 19 structs and enums, including those the messages take from `eth_attest_core` (`AnchorWitness`, `StorageProof`, …) and `bridge_token_core` (`BurnNotice`) |
| `x-rfp022` | what format 2 cannot say: the account kinds (`config`, `root`, `nullifier`) with their PDA seeds and state types, the untagged burn notice, which actor emits each event and on which delivery, the rewrites listed below, `retired` (`Instruction::Init` and `InitAttested`, which the program refuses and keeps only so older blocks decode), and `variant_docs` (the program's doc comment for each `Instruction`, `AdminOp` and `Effect` variant, which says, for example, which PDA each effect goes to). SPEL readers ignore unknown keys. |

Account kinds (`x-rfp022.actors`; PDA = `SHA256("/LEE/v0.2/AccountId/PDA/" ‖ 8 zero bytes ‖ program ‖ seed)`):

| account | seed | state |
| --- | --- | --- |
| config | the 32 bytes `/RFP022/bridge/config/v1/000000/` | `Config`, or `WoundDownConfig` once the failsafe wind-down is proven. Its native balance (not state) is the float. |
| root (stand-in only) | `SHA256("/RFP022/bridge/root/v1" ‖ root)` | `Mark` once the attestor records the root; no state before |
| nullifier | `SHA256("/RFP022/bridge/claim-nullifier/v1" ‖ nullifier)` | `Mark` once a claim spends it; no state before |

The program has three state shapes and no tag that tells them apart, so `spel inspect` needs
`--type <name>`; the account kind says which type applies.

## Regenerate, check, test

From this directory, with the workspace toolchain (`lez-bridge/rust-toolchain.toml`, 1.98.1):

```sh
cargo run --release --bin lez-bridge-idl -- --out ../artifacts/lez_bridge-idl.json
```

```sh
cargo run --release --bin lez-bridge-idl -- --check ../artifacts/lez_bridge-idl.json
```

```sh
cargo test
```

With no argument, `lez-bridge-idl` prints the IDL to stdout. Inside this job,
`bash .job/tests.sh gen` and `bash .job/tests.sh unit` run the first and the last command.

Regenerate whenever `bridge/src/lib.rs` changes. The test `the_committed_idl_is_what_the_source_generates`
fails until the artifact matches the source again.

## How the generator reads a program that was not written with SPEL

The generator reads a temporary copy of `bridge_core`. The program's own source is never
changed: the guest is `actor_entrypoint!(raw bridge_core::handle)`, so changing any byte of
`bridge_core` would change the deployed image. Each rewrite of the copy is guarded, so a change to
the program makes generation fail rather than produce a wrong IDL. The test
`the_rewrites_refuse_a_changed_program` makes those changes in a temporary copy and checks that
the generator refuses each one.

1. **Dependencies.** The generator follows only `path = …` dependencies, and `bridge_core` declares
   its dependencies as `workspace = true`. The copy's `Cargo.toml` names the workspace's path
   dependencies (`token`, `attest/core`) by their real directories, so the generator reads their
   types from their own source.
2. **`Balance`.** `lee_core` is a git dependency, which the generator does not read. The copy
   defines `Balance = u128`, which is `lee_core::account::Balance`. The tests check this at
   compile time (`let _: u128 = MAX_SPONSOR_AMOUNT`) and against real bytes. Generation fails if
   `bridge_core`'s `lee_core` import changes.
3. **The wind-down flag.** `Config::mint_wound_down` is a `WoundDown` with a hand-written Borsh
   encoding. It is the last field of `Config`, and it is no byte while false and the byte `1` once
   true, so configs written before the flag existed still decode. Format 2 has no type for an
   optional trailing byte. The IDL's `Config` therefore leaves the field out. That is every
   config that has not wound down, and what `Effect::Init` carries (the program always builds it
   with the flag false). The IDL-only `WoundDownConfig { config: Config, mint_wound_down: bool }`
   describes a config that has wound down: the same bytes, plus one. Generation fails if the
   field stops being `Config`'s last, if its encoding changes, or if any other type holds a
   `WoundDown`.
4. **The PDA marker.** A recorded root PDA or a spent nullifier PDA holds the single byte
   `MARK = [1]`, which has no Rust type. The IDL-only `Mark(u8)` describes it. Generation fails
   if `MARK` changes.
5. **Events.** The program emits events with `event("<Name>", &value)` and has no events module.
   The generator reads the names from those calls; each name is the payload struct of the same
   name. It passes them to the generator as an `idl_events` module. The namespace comes from
   `fn selector`'s literal (`rfp022_bridge`), not from the crate-derived default (`bridge`).
   Generation fails on an event whose name is not a literal, and on a new event until
   `EVENTS_ON` in `src/lib.rs` says on which delivery it is emitted.
6. **The burn notice.** A message from another program (the token program's `BurnWithNotice`) is
   decoded as a raw `BurnNotice`, with no `Message` tag. A second generator run reads
   `BurnNotice` from `bridge_token_core`, through a holder struct that is not in the IDL, and its
   definition is merged into `types`. `x-rfp022.inbound` says when the program takes it.

The IDL-only types live in an `idl_only` module that is appended to the copy, never to the
program.

`x-rfp022.variant_docs` is read with `syn` from `bridge/src/lib.rs`, because the generator drops
variant docs. `x-rfp022.retired` lists the variants documented `RETIRED`. Generation fails
unless those are exactly the variants of the program's one `INIT_RETIRED` refusal.

## The tests

- `tests/idl.rs`:
  - **Values from `bridge_core`.** For every `Instruction`, `AdminOp`, `Effect` and `RootSource`
    variant, `Config` and `WoundDownConfig`, `TokenEntry`, the attestation types, the four events,
    `BurnNotice` and `Mark`, the test builds a value with `bridge_core` and has it Borsh-encode the
    value. The bytes must decode through the IDL alone, field by field: each field's bytes are the
    program's encoding of that field. They must decode to the last byte, encode back to the same
    bytes, and decode with SPEL's own decoder.
  - **Variant guard.** `match`es and `let` patterns with no wildcard name every variant and
    field, so a new variant or field does not compile until the test names it. The samples must
    then cover every IDL variant at the tag the program gives it.
  - **Artifact and pins.** The artifact must equal the generated output and parse with
    `SpelIdl::from_json`. `Cargo.lock` must pin SPEL v0.8.1 and LEZ v0.4.1.
  - **PDA seeds.** The test recomputes the seeds from `x-rfp022` and compares them with
    `config_address`, `root_address` and `nullifier_address`.
  - **Variant docs.** It checks that the IDL's variants carry no docs and that
    `x-rfp022.variant_docs` and `retired` are the program's.
  - **Guards.** `the_rewrites_refuse_a_changed_program` checks that each guard above refuses a
    changed program.
- `tests/program.rs`:
  - **The program's own bytes.** It runs `bridge_core::handle`, the guest's entry point, natively
    over a stand-in deployment and an RFP-021 deployment. The RFP-021 deployment uses real
    Merkle-Patricia storage proofs from `eth_attest_core`'s testkit.
  - **What it decodes.** Every message the program sends to its own actors, every state it
    writes and every event it emits decodes through the IDL. That covers every `Effect` and
    `AdminOp`, every live `Instruction`, the burn notice, all three state types and all four
    events. Each event is found by its selector, and was emitted on the delivery `x-rfp022.events`
    names.
  - **Retired instructions.** The retired `Init` and `InitAttested` decode, and the program
    refuses them.

## Known gaps (what format 2 cannot express)

- **The trailing wind-down byte.** It is described as two state types instead of one optional
  byte (rewrite 3). A reader picks `Config` or `WoundDownConfig` by the account's length, or by
  trying both. Only one of them decodes a given config to the last byte.
- **The untagged burn notice.** It is not a `messages` entry, because a message there is
  identified by its tag byte. It lives in `types` and in `x-rfp022.inbound`.
- **Variant doc comments.** Format 2 has none (SPEL's `IdlEnumVariant` is a name and fields).
  SPEL tools show the retired `Init` and `InitAttested` as ordinary variants, and show no text
  for any variant. The program's variant docs and the retired list are in `x-rfp022`, which
  only readers that look for them see.
- **Which actor takes which message.** Format 2 does not say this (`Instruction` goes to the
  signer's own actor, each `Effect` to one PDA). It is in `x-rfp022` (`messages`, `actors`,
  `variant_docs`).
- **SPEL's CLI was not tested on this IDL.** The program's instructions sit one enum deeper than
  SPEL's examples: the `instruction` message has one field, `0`, which holds the whole
  `Instruction`. SPEL's CLI takes such a field as JSON (`{"AttestRoot": {"root": "…"}}`), but
  `spel send` and `spel encode` were not exercised here. The tests use SPEL's library reader and
  decoder, not its CLI.
