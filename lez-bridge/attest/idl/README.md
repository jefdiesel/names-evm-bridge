# eth_attest_idl: the RFP-021 attestation program's SPEL IDL

RFP-021 Usability #4. `../artifacts/eth_attest-idl.json` is the IDL of the attestation program
(`lez-bridge/attest/program`, its types in `attest/core`, crate `eth_attest_core`) in SPEL's IDL
format 2 for actor programs. SPEL's own generator, `spel_framework_core::idl_gen::generate_idl`
from **SPEL v0.8.1** (commit `2258072f`, which pins LEZ v0.4.1), wrote it by reading the program's
source. This crate runs that generator. It is its own Cargo workspace, and neither the program
nor its guest links anything from it. The method is `lez-bridge/bridge/idl`'s.

## What the IDL holds

| part | contents |
| --- | --- |
| `name` | `rfp021_attest`: the namespace the program hashes for event selectors (`fn event` in `attest/program/src/lib.rs`) |
| `messages` | the program's `Message` enum, so each message's first byte is its real tag: `Instruction` (0, from a transaction), `Effect` (1, between the program's own actors), `Query` (2, from any consumer) |
| `state_types` | `InstanceConfig`, `LcSummary`, `AnchorRecord`, `JobState`: the untagged states of the config, store, anchor and job PDAs, in that order |
| `events` | `Advanced` (emitted by the store on `Effect::Advance`), selector `sha256("rfp021_attest::Advanced")[..8]` |
| `types` | every struct and enum the messages and states use, plus the statements a consumer asserts (`StorageStatement`, `AccountStatement`, `LogStatement`) |
| `x-rfp021` | what format 2 cannot say: the account kinds with their PDA seeds and state types, the statements, who sends each message kind, the rewrites below, and `variant_docs` (the program's doc comment for each `Instruction`, `Effect` and `Query` variant). SPEL readers ignore unknown keys. |

The four states have no tag that tells them apart, so `spel inspect` needs `--type <name>`; the
account kind says which type applies.

## Regenerate, check, test

From this directory, with the `lez-bridge` toolchain (1.98.1):

```sh
cargo run --release --bin eth-attest-idl -- --write ../artifacts/eth_attest-idl.json
```

```sh
cargo run --release --bin eth-attest-idl -- --check ../artifacts/eth_attest-idl.json
```

```sh
cargo test --release --locked
```

`--out` is accepted for `--write`, as in `lez-bridge-idl`. With no argument the IDL goes to stdout.
Regenerate whenever `attest/core/src` or the program's events change: the test
`the_committed_idl_is_what_the_source_generates` fails until the artifact matches the source.

## How the generator reads a program that was not written with SPEL

The generator reads a temporary copy of `attest/core`; the program's own source is never changed
(the bridge guest links `eth_attest_core`, so any byte changed there changes a deployed image).
Each rewrite of the copy is guarded, and `the_rewrites_refuse_a_changed_program` checks that a
changed program makes generation fail rather than produce a wrong IDL.

1. **The manifest.** `attest/core/Cargo.toml` inherits from the `lez-bridge` workspace, and the
   generator follows only `path = …` dependencies. The crate has none, so the copy's manifest
   names the package alone. Generation fails if it gains one.
2. **A tuple.** `KeyWitnesses.absent` is `Vec<(u16, G1Uncompressed)>`, and the generator refuses
   tuples. The copy has `Vec<AbsentKey>`, `AbsentKey { index: u16, key: G1Uncompressed }`: the
   same Borsh bytes.
3. **Events.** The program emits `event("<Name>", &<Struct>)`. The names come from those calls
   (each must be a struct of the same name in the core crate) and reach the generator as an
   `idl_events` module in the copy; the namespace is the literal in `fn event`.
4. **The statements** are no message or state type. A second generator run reads them through an
   IDL-only holder (`IdlStatements`, not in the IDL), and their definitions are merged into
   `types` (a type generated two ways fails).
5. **Variant docs.** Format 2 keeps docs on messages and fields only; `x-rfp021.variant_docs` takes
   each variant's doc comment from `attest/core/src/lib.rs` with `syn`.

A generator warning (an unreadable type or dependency) is an error.

## Tests

`tests/idl.rs` decodes and re-encodes every `Instruction`, `Effect` and `Query` variant, the four
account states and the statements through the IDL alone, and checks SPEL's own decoder
(`decode_message`, `decode_named`) takes the same bytes. It decodes the real stores, config and
anchor recorded from the public demo chain, checks the event selector, pins SPEL v0.8.1 and LEZ
v0.4.1 in `Cargo.lock`, and checks that lee_core v0.4.1's PDA rule over the core's seeds gives the
recorded addresses (the rule `lc-follower` and `lez_light_client` compute by hand).
