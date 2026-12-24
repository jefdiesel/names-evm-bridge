# Requirements: scope and state, one row per requirement

<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

Every numbered requirement of Logos RFP-022 (private wrapped ERC-20 and ETH bridge) and RFP-021 (Ethereum state attestation), in the RFP's own words (shortened), with the scope of this proposal, the milestone that delivers it, and its state on 2026-12-24 (states first counted 2026-11-14, moved on 2026-11-16, brought to `docs/EVIDENCE.md` on main `5322a30` on 2026-11-18 (branch `rfp-docs`), and on 2026-12-24 to `docs/EVIDENCE.md` and the test index `docs/rfp/TESTS.md` on branch `l1sig-041`). RFP texts: `logos-co/rfp`, `RFPs/RFP-022-wrapped-erc20.md` and `RFPs/RFP-021-ethereum-state-attestation.md` at commit `916fffc` (wording unchanged at `920fad92`). Each row names the record behind its state: an evidence row, a test file (`docs/rfp/TESTS.md` lists the tests of every hard requirement under the same id) or a branch. `DESIGN.md` §12 has more detail under the same ids; on 2026-12-24 some of its states are older than this table's.

- **Scope:** In; In-dev (in scope, with a deviation stated in the proposal and in `DESIGN.md` §11); Cond (delivered only if the week-2 gate on a trustless outbound proof says go, milestones M2 and M6); Desc (descoped, reason given).
- **Today:** PUB ran on a public network (the Sepolia testnet; our own public LEZ v0.4.0-rc3 chain, which runs standalone and is not a Logos network; or the public Logos testnet, LEZ v0.4.1, where we have only read so far; named); LOC ran on a local chain; TST unit or simulation tests only, including a script that checks a document against the code or the RFP; DES designed (for a requirement whose deliverable is a document: written in this repository, file named, not yet reviewed by Logos, and no script checks it); NS not started. [ext] marks a dependency on another party.
- **What counts.** A run (PUB, LOC) counts when `docs/EVIDENCE.md` records it, in the copy on the same branch as this file (on `l1sig-041` that copy also has the reads on the public Logos testnet, which main does not have yet), including results whose code is still on a branch (the branch is named: v6 `v6-lc`, v7 `v7-seqsig`, the light client's public path `public-update` (merged into `l1sig-041`, not into main), the open relay `open-relay`). TST counts when a test in this tree covers the row (the tests named in `docs/rfp/TESTS.md` are checked to exist by `scripts/check-requirement-tests.py`), or a CI result the evidence page records (RFP-021 R12); "TST partial" marks a row covered only in part (RFP-022 R11: 4 of the 125 in-scope rows still have no test). Work on branches that the evidence page does not record yet, and results recorded only elsewhere (for example in `DESIGN.md`), are noted as "branch X: …" or "not in the evidence page" and do not count.

## Counts (hard requirements)

127 numbered hard requirements: 68 in RFP-022, 59 in RFP-021.

| Scope | Count | Which |
|---|---:|---|
| In, unconditionally | 112 | |
| In, with a stated deviation | 6 | RFP-022 F3, F10, F11, F13, F14, F16 |
| In, with an outbound part that depends on the week-2 gate | 4 | RFP-022 F12 (also a deviation), R10, P5, PP3 |
| Conditional on the week-2 gate | 3 | RFP-022 F7, S9, PP2 |
| Descoped (independent audit; Logos procures it, M8 supports it) | 2 | RFP-022 S1, RFP-021 Sup8 |

| Furthest state any part has reached today (2026-12-24) | Count | On 2026-11-18 |
|---|---:|---:|
| PUB, a public network | 31 | 30 |
| LOC, a local chain | 32 | 30 |
| TST, tests only | 60 | 25 |
| DES, designed (or a document written) | 0 | 23 |
| NS, not started | 4 | 19 |

**Summary:** **63 of 127** hard requirements have run on a chain (31 PUB, 32 LOC) and **64** have not yet run on any chain (60 TST, 0 DES, 4 NS), as of 2026-12-24. Since 2026-11-18 almost every move is into TST: the bridge app's and the light-client follower's tests, the two SPEL IDLs, the two job modules, and the scripts that check the documents (`scripts/test_docs.py`, `scripts/test_lc_cost_model.py`). Per RFP (each row at the furthest state any part has reached): RFP-022 20 PUB, 20 LOC, 27 TST, 0 DES, 1 NS (S1, the audit); RFP-021 11 PUB, 12 LOC, 33 TST, 0 DES, 3 NS (Sup8, the audit, and Sup9–10, the catalog).

Soft requirements (10): 5 offered (RFP-022 Soft1 as a written migration path only, Soft3, Soft4, Soft5; RFP-021 Soft5), 5 not offered (RFP-022 Soft2; RFP-021 Soft1–4).

## RFP-022

| Id | RFP words | Scope | M | Today |
|---|---|---|---|---|
| F1 | "vault that escrows deposits of any ERC-20 … plus native ETH" | In | 1 | PUB Sepolia (v2–v7). Branch `erc20-path`: a USDC/USDT/DAI/WETH matrix, TST |
| F2 | "A deposit must not … reveal its LEZ destination" | In | 1 | PUB Sepolia |
| F3 | mint "on cryptographic verification … consume the attestation primitive" | In-dev (nullifier) | 1, 3 | PUB our public chain: claims with no attester key on v6 and v7 (LEZ 23408, 23909, 24717, 27401; code on branches `v6-lc`, `v7-seqsig`); the default v5 still takes roots from our attester |
| F4 | "both a private LEZ account and a public LEZ account" | In | 1 | PUB our public chain: private (LEZ 3069, 15255, 23909), public (23408) |
| F5 | burn "must not … reveal its Ethereum destination" | In | 1 | PUB our public chain (public burns; private burns LEZ 15395 on v5, 24073 on v6) |
| F6 | burn from "either a private or a public LEZ account" | In | 1 | PUB our public chain (public, self-paid and relayed; private on v5 and v6) |
| F7 | vault releases "on cryptographic verification of a valid LEZ burn" | Cond | 4, 6 | PUB Sepolia + our public chain, real proofs, RISC Zero verifier 3.1.0: v4, v5 and v6 with one submitter key's word on which LEZ blocks count; v7 (branch `v7-seqsig`) on 2 of 3 stand-in signer keys of ours with a contest window (signers check neither privacy receipts nor public execution yet, so on our one sequencer v7 trusts us); LEZ blocks never proved final; v8, the accredited-committee route (`vault/src/L1SigGate.sol`, `lez-bridge/l1sig/`), TST (`vault/test/L1SigGate.t.sol`, `vault/test/L1SigGateWindDown.t.sol`), not deployed; trustless G2 Cond |
| F8 | amounts "must not identify"; "effect on anonymity-set size" | In | 1, 7 | PUB denominations; LOC pairing measured over 20 users (`privacy-test-20261117`, development receipts); the effect on set size stated (`docs/rfp/COMMITTED-AMOUNTS.md` §2) and a small set said plainly in the bridge app, TST (`modules/lez_bridge/rust-lib/src/privacy.rs`); a measured set-size analysis NS |
| F9 | "recover every one of their own unclaimed deposits and unreleased burns" | In | 1, 5 | LOC public and private accounts, 45/45 deposits and 30/30 exits from the phrase alone (`privacy-test-20261117`, development receipts); web-page deposits not seed-derived; the bridge app finds burns from the phrase plus the withdrawal address (`recover_exits`), TST (`modules/lez_bridge/rust-lib/src/tests_sendback.rs`). Branch `imported-accounts`: imported Names accounts, TST |
| F10 | admin "can register … and deregister a token"; delisting docs | In-dev (own admin) | 1, 7 | PUB register; TST deregister; delisting doc `docs/rfp/DEPLOYERS.md` §4 |
| F11 | "Global and per-token deposit and redemption caps" | In-dev (no LEZ cap) | 4 | TST; set on Sepolia |
| F12 | finality depth "configurable by the admin authority per deployment" | In-dev; outbound Cond | 4, 6 | inbound PUB (v6, v7: Ethereum finality through the light client, fixed per instance); outbound NS (no admin-set depth; v8's gate, not deployed, fixes an L1 finality bound and a contest window per deployment at deploy, `vault/src/L1SigGate.sol`) |
| F13 | "protocol fee … on both minting and burning … on LEZ" | In-dev (Ethereum side) | 1 | TST |
| F14 | freeze "globally or for a single registered token … independently" | In-dev (own code) | 1, 4 | TST; LEZ global freeze LOC, and in CI on a local chain the LEZ mint and burn freezes and the vault's deposit freeze (evidence row "End-to-end tests in CI"); the vault's admin timelock is closed in code on main and its timelocked unfreeze runs in that CI, not deployed (no vault v2–v7 has it); the LEZ bridge has none yet |
| F15 | each deployment "refers to a specific" deployment on the other chain | In | 1, 4 | Ethereum side PUB; LEZ side PUB our public chain (v3 onward; v6, v7 bind the light-client instance in `zoneId`) |
| F16 | "multiple entities each operate under their own independent configuration" | In-dev (one config per program) | 1, 7 | TST |
| F17 | ERC-20s whose transfer "do not return a boolean (USDT)" | In | 1 | TST. Branch `erc20-path`: USDT in a four-token matrix, TST |
| U1 | "a Logos core module" for users and admin | In | 5 | PUB our public chain (unreleased Names Wallet builds: claims LEZ 4852, 5084, 5249, 27401); TST, private claim and burn calls in Names Wallet mode included (`modules/lez_bridge/rust-lib/src/tests.rs`, `tests_names.rs`) |
| U2 | "a Logos mini-app" incl. registry view and admin UI | In | 5 | PUB our public chain ("Claim a deposit", unreleased); admin UI TST (`modules/journeys/08-admin.journey`) |
| U3 | "Logos module accompanied by a Logos Core headless CLI/daemon" | In | 5 | TST: `modules/lez_bridge_operator` runs `outbound_watch`, `outbound_prep` and `claim_relay` as module jobs with logs and a clean stop, and its headless service stops cleanly on SIGTERM (`modules/lez_bridge_operator/rust-lib/src/jobs.rs`, `modules/lez_bridge_operator/service/test_install_service.py`); on our public chain the relay, settlement service and outbound updater have run as Python scripts (evidence rows from 2026-11-16); headless runs of the jobs on 2026-12-24 are not in the evidence page |
| U4 | "an IDL … using the SPEL framework" | In | 5 | TST: the bridge program's SPEL IDL, SPEL v0.8.1 on LEZ v0.4.1 (`lez-bridge/bridge/artifacts/lez_bridge-idl.json`; `lez-bridge/bridge/idl/tests/idl.rs`, `program.rs`) |
| U5 | mitigations "enabled by default"; leak indicator | In | 4, 5 | LOC one-time recipient; TST the indicator and the random claim and release delay, on by default in the bridge app (`modules/lez_bridge/rust-lib/src/privacy.rs`, `delay.rs`) |
| U6 | the private path "is the pre-selected option" | In | 5 | TST |
| U7 | "explain what is public and what is private at each step" | In | 7 | TST: the bridge app's privacy report says what each choice makes public (`modules/lez_bridge/rust-lib/src/privacy.rs`); document `docs/rfp/USERS.md` §2, no check of its prose |
| U8 | "clear, actionable error messages" that do not reveal the deposit | In | 1 | LOC |
| U9 | "change the targeted Ethereum RPC … and … LEZ sequencer" | In | 5 | TST |
| U10 | modules "in a module catalog of the team's own" | In | 5 | TST: `scripts/check-catalog.py lez_bridge lez_bridge_ui` passes against the public catalog (size, sha256, manifest, macOS and Linux variants, release workflow): `lez_bridge` and `lez_bridge_ui` 0.1.0, released 2026-11-28, the build before the LEZ v0.4.1 port; the v0.4.1 builds are not released |
| R1 | "Minting is atomic" | In | 1 | LOC |
| R2 | "Redemption is atomic at each stage" | In | 1 | PUB burns and releases (v4–v7); failure paths TST |
| R3 | "No deposit can be claimed twice and no burn redeemed twice" | In | 1, 4 | LOC one chain; across chains TST (v3) |
| R4 | "A valid claim remains valid indefinitely" | In | 1 | TST |
| R5 | "Position recovery is complete" | In | 1 | LOC public and private accounts (`privacy-test-20261117`, development receipts); the bridge app's restore, deposits from the phrase and burns from the phrase plus the withdrawal addresses (`recover`, `recover_exits`), TST (`modules/lez_bridge/rust-lib/src/tests_sendback.rs`) |
| R6 | RPC failure "able to resume without duplicating work" | In | 5 | TST: the bridge app's polls and scans resume after RPC failures and never repeat a send (`modules/lez_bridge/rust-lib/src/tests_r6.rs`); an interrupted log fetch resumes from its checkpoint (`lez-bridge/client/tests/fetch.rs`); the RFP-021 follower backs off and resumes (`lez-bridge/attest/follower/tests/engine.rs`) |
| R7 | "interrupted user-side operation does not consume … entitlement" | In | 4 | TST: an uncertain marker saved before each send, a restart reads the chain before acting again, a damaged state file kept and refused (`modules/lez_bridge/rust-lib/src/tests_r7.rs`) |
| R8 | "mature, audited proof-system implementations" | In | 1 | TST (RISC Zero: Ethereum-side provers and verifier 3.1.0, LEZ side LEZ's own, 3.0.5 on our rc3 chain and 3.1.0 on LEZ v0.4.0 and v0.4.1; Helios; `docs/rfp/REUSE.md`; versions held to `VERSIONS.toml` by `scripts/check-versions.mjs`) |
| R9 | third-party outage: "document the effect, and mitigate it" | In | 7 | TST the bridge app's part: Sepolia RPC providers fail over per failure kind, and a down or refusing claim relay leads to the self-paid path (`modules/lez_bridge/rust-lib/src/tests_r9.rs`); document `docs/rfp/SECURITY-AND-TRUST.md` §8, no check |
| R10 | "full deposit and redemption round trip … included in CI" | In; with real proofs Cond | 6, 7 | PUB round trips with real proofs: v4, v5 (private), v6 (public and private), v7 (LEZ blocks never proved final); LOC the judge demo (executed); in CI, executed and mock-verified, on every push to main (`e2e.yml`, [run 46157619959](https://github.com/jefdiesel/names-evm-bridge/actions/runs/46157619959)) |
| R11 | "Every hard requirement has at least one corresponding test" | In | 7 | TST partial: `docs/rfp/TESTS.md` names the tests of each hard requirement of both RFPs and `scripts/check-requirement-tests.py` checks that each named test exists; 123 of 125 in-scope rows have a test, 2 say NO TEST (mostly documentation and measurement rows); met when `--strict` passes |
| R12 | developer docs for the core module "including position recovery" | In | 5, 7 | TST: `modules/lez_bridge/DEVELOPER.md` (both flows, position recovery), held to the module's calls by `modules/lez_bridge/rust-lib/src/tests_devdoc.rs`; no check of its prose |
| R13 | docs for "the CLI and any operator-facing components" | In | 5, 7 | TST: every `lez-bridge` subcommand is in the user or operator documents, and every operator job and setting in `docs/OPERATOR.md` (`scripts/test_docs.py`, the R13 tests); documents `docs/rfp/USERS.md`, `docs/rfp/OPERATORS.md`, `docs/OPERATOR.md` |
| R14 | docs for "the deployer journey" | In | 7 | TST: `docs/rfp/DEPLOYERS.md` (an outline) covers each step the RFP lists, and every command and vault call it shows exists (`scripts/test_docs.py`, the R14 tests) |
| P1 | claim and mint "within a single LEZ public transaction" | In | 1 | LOC 390,756 cycles |
| P2 | extra LEZ-side verification and "amortised per-deposit cost" | In | 1, 7 | LOC measured; amortised DES |
| P3 | "Ethereum-side gas cost of a deposit, of a release" | In | 1, 4 | PUB deposits, updates and releases with real seals (v4–v7) |
| P4 | proving "on a mid-range laptop and on the lowest specification" | In | 4 | LOC one desktop |
| P5 | latency "broken down by" finality, proving, delay, verification | In; outbound Cond | 7 | TST: `DESIGN.md` §6.1b gives the deposit and redemption latency stage by stage with totals per route, every figure checked against its record (`scripts/test_bridge_costs.py`); the stages no file records (block inclusion, the burn, the LEZ finality wait, the updater's schedule) are marked not measured |
| P6 | "compute resources … of any off-chain component" | In | 1, 7 | PUB outbound updater and wrap (v4, v5 unattended; an 8 GB and a 16 GB desktop proving back to back, 2026-11-17); LOC light-client private updater |
| P7 | state growth "projected at 1M and 10M operations" | In | 7 | TST: `DESIGN.md` §6.2a projects the Ethereum slots, bytes and gas and the LEZ accounts at 1M and 10M operations as arithmetic from the code (2 new slots per steady deposit), checked by `scripts/test_bridge_costs.py`; LEZ's storage cost is not measured |
| Sup1 | "deployed and tested on a public Ethereum testnet and LEZ testnet 0.4" | In | 7 | PUB Sepolia; LEZ testnet 0.4 NS: the public Logos testnet (LEZ v0.4.1) is live and we have read it (evidence page, the testnet reads); the RFP-021 light client is deployed there (`docs/lc-testnet-20261224.md`), the bridge not yet |
| Sup2 | "modules work on both Linux and MacOS" | In | 5 | TST: the 13 headless-Basecamp journeys pass on Linux x86_64 (`scripts/run-journeys-linux.sh`) and on macOS, on the same module trees (`docs/linux-journeys-20261224/RECORD.md`, 2026-12-24); run by hand, not in CI |
| Sup3 | built with "logos-modules-release-action" | In | 5 | TST: the same check finds both modules' release workflows going through `_release-module.yml`, which uses logos-co/logos-modules-release-action (v1), and the published packages equal the index (0.1.0) |
| Sup4 | "design decision log in repo" | In | 1 | TST: every `docs/DECISIONS.md` entry has context, options, choice and rationale (`scripts/test_docs.py::test_rfp022_sup4_decision_log_entries_complete`); entries before 2026-11-19 reconstructed |
| S1 | "independent third-party … audit"; report published | Desc: Logos procures; we support (M8) | 8 | NS |
| S2 | both sides "must reject invalid proofs" | In | 1, 4 | PUB a changed seal refused by Sepolia's verifier (v4 round trip) and the attester's root refused by the v6 bridge (LEZ 23349); LOC; TST |
| S3 | a submitter cannot "redirect funds, inflate their fee, or replay" | In | 1, 4 | TST (H2 fix, v3) |
| S4 | caps: "document recommended defaults and the reasoning" | In | 4 | TST: the cap values the documents state equal the deploy scripts', and the v8 script sets `DESIGN.md` §6.1a's recommended floor (`scripts/test_docs.py::test_rfp022_s4_documented_cap_values_match_the_deploy_scripts`); defaults and reasoning in `DESIGN.md` §6.1a |
| S5 | freeze "exercisable independently on each half" | In | 1, 4 | LOC (also in CI on running chains: the LEZ mint and burn freezes and the vault's deposit freeze, each set separately; evidence row "End-to-end tests in CI"); TST; the vault's admin timelock is closed in code on main, not deployed (no vault v2–v7 has it); the LEZ bridge has none yet |
| S6 | "total wrapped supply on LEZ must never exceed the vault's holdings" | In | 1, 4 | LOC; TST (C1 fix, v3) |
| S7 | user docs state "the trustless verification model" | In | 7 | TST: `docs/rfp/USERS.md` §1 states the trust model and names each off-chain participant as liveness-only (`scripts/test_docs.py::test_rfp022_s7_user_doc_states_trust_model_and_each_participant_role`) |
| S8 | "The verification logic cannot be swapped" | In | 1 | PUB immutable LEZ programs on our public chain; v4 still releasing beside v5 (a migration); TST |
| S9 | failsafe that "must not become a backdoor" | Cond (built in M6; with no-go, documented only) | 6 | LOC Ethereum half (`failsafe-20261117`, executed, on the variant `BridgeVaultFailsafe.sol`, never deployed and removed on 2026-12-20; known limit of that run: wind-down fixed `finalState` without checking LEZ minting stopped, so a late exit could be paid while the same deposit is reclaimed); TST the M6 order that closes it in code: the LEZ mint stop, G2's wind-down and the vault's final rule, now in `vault/src/BridgeVault.sol` (`lez-bridge/bridge/tests/wind_down.rs`, `lez-bridge/outbound/core/tests/wind_down.rs`, `vault/test/failsafe/`; through v8's gate, `vault/test/L1SigGateWindDown.t.sol`); not deployed |
| PP1 | "Inbound unlinkability" | In | 7 | LOC pairing measured, 1/20 against 1 by chance (`privacy-test-20261117`, development receipts); leak checks |
| PP2 | "Outbound unlinkability" | Cond | 6, 7 | LOC pairing measured, 0/20 (same record; releases executed, not proved) |
| PP3 | no destination revealed "over full event and state diffs for a complete round trip" | In; round trip Cond | 7 | LOC full capture of complete round trips, storage diffs included (same record, development receipts); with real proofs NS |
| PP4 | linking information "must never leave the user's control" | In | 1, 5 | LOC (our settlement service is an exception when used: `docs/rfp/USERS.md` §5) |
| PP5 | rejected, repeat and cap rejection "indistinguishable" | In | 1 | LOC; TST |
| PP6 | "document precisely what that party learns"; switch per operation | In | 5 | LOC two open relays with failover (branch `open-relay`); per-claim relay choice exists; doc `docs/rfp/USERS.md` §5 |
| PP7 | "The default configuration must be the private one" | In | 1, 5 | LOC one-time recipient; rest TST: every flow private with no choice made, each weakening override refused until confirmed (`modules/lez_bridge/rust-lib/src/privacy.rs`) |
| Soft1 | "Committed amounts"; "document the intended migration path" | In: path only | 7 | DES (outline, `docs/rfp/COMMITTED-AMOUNTS.md`: the deployed vaults cannot adopt it in place) |
| Soft2 | "viewing keys" | Desc: not offered | — | NS |
| Soft3 | "per-token release delay" | In | 1 | TST |
| Soft4 | "pluggable" proof-system components | In | 1 | DES (image ids per vault version) |
| Soft5 | "Common Ethereum wallet compatibility" | In | 1 | PUB deposit page, Sepolia |

## RFP-021

| Id | RFP words | Scope | M | Today |
|---|---|---|---|---|
| F1 | "Run the Ethereum light client inside the LEZ program" | In | 1 | PUB our public chain: finality updates as public transactions and six committee handoffs over seven days unattended (2026-11-18 00:36 to 2026-11-25 02:51 UTC: 354 transactions, none refused; `lc-public`, `lc-handoff`, `public-demo/prove/lc-7day`; code on branch `public-update`); LOC proved private update |
| F2 | "reject any header that is not" finalised | In | 1 | TST (incl. the consensus-specs vectors, branch `public-update`) |
| F3 | inclusion of "an account, a contract storage slot, and an event log" | In | 1, 3 | PUB storage slot (v6 and v7 claims); LOC account and receipt-log statements on real Sepolia data (`statements-20261117`, branch `public-update`) |
| F4 | predicates "at least equality and inequality" | In | 1 | TST (`Eq`, `Ne`; ordering comparisons not built) |
| F5 | chain binding "tested across mainnet and at least one testnet with the same contract address" | In | 3 | LOC E07 on a local chain (`error-codes-20261117`); TST, the same contract address, slot and proof refused under a mainnet-bound consumer, one direction only (`lez-bridge/attest/program/tests/instance.rs`); the other direction NS |
| F6 | "deterministic, collision-resistant identifier" | In | 1 | TST |
| F7 | "implemented and tested as a LEZ program on testnet" | In | 3, 7 | PUB our public chain (inclusion checked inside the v6 and v7 claim transactions); the published SPEL IDL, TST (`lez-bridge/attest/idl/tests/idl.rs`); on LEZ testnet 0.4 NS (the public Logos testnet is live; nothing of ours is deployed there) |
| F8 | "must not introduce any correlation signal" | In | 1, 7 | LOC byte searches; an attested claim's full state and event diffs held to an allowlist, TST (`lez-bridge/bridge/tests/privacy_outputs.rs`) |
| F9 | parameters write-once; core module API to "verify an instance's checkpoint" | In | 1, 3 | TST; the core module reads an instance's checkpoint and chain and checks its id, TST (`modules/lez_light_client/rust-lib/src/tests.rs`); checking a checkpoint against public Ethereum sources NS [ext] (the Logos Ethereum module has no such call yet) |
| F10 | outside the weak-subjectivity period "replaced by a freshly initialised instance" | In | 3 | LOC a stale-checkpoint update refused on a local chain in CI: the sequencer dropped it, the store unchanged (development receipts; evidence row "End-to-end tests in CI", [run 46157619959](https://github.com/jefdiesel/names-evm-bridge/actions/runs/46157619959)); TST the refusal past the bound (CLI pre-check and native tests, branch `public-update`; the instance behind v6 and v7 runs that image) and the follower stopping there (`lez-bridge/attest/follower/tests/engine.rs`); doc `docs/rfp/LIGHT-CLIENT-SPEC.md` §6, §8 |
| F11 | "Advancing the tracked consensus state is permissionless" | In | 1 | PUB updates from a throwaway account with no role (`lc-handoff`); LOC fresh account (rc1) |
| F12 | "liveness roles, not trust roles" | In | 1, 7 | TST: `docs/rfp/SECURITY-AND-TRUST.md` names every off-chain participant and states safety or liveness for each (`scripts/test_docs.py::test_rfp021_f12_every_offchain_participant_safety_or_liveness`; §7, §8) |
| F13 | "no instruction that rewrites an initialised instance's checkpoint" | In | 1 | TST |
| F14 | "any Ethereum-consensus chain, mainnet or testnet" | In | 1 | PUB Sepolia instances on our public chain; TST mainnet |
| F15 | "Multiple independent instances coexist under the same program" | In | 1 | LOC |
| U1 | "a Logos core module" for consumers and operators | In | 3, 5 | TST: the `lez_light_client` core module produces and checks attestations, submits updates (a dry run unless confirmed) and reads an instance's checkpoint and chain (`modules/lez_light_client/rust-lib/src/tests.rs`); its first send on a test chain (2026-12-24) is not in the evidence page |
| U2 | CLI incl. a dry run with "the same typed error codes" | In | 3 | LOC CLI with typed codes and its dry run (`cli-ws-20261117`, `error-codes-20261117`, branch `public-update`) |
| U3 | "update-submitting component … Logos module … headless CLI/daemon" | In | 3 | TST: `lc-follower` sends, logs JSON lines, exits cleanly on SIGTERM and reads Ethereum through the Logos beacon and RPC modules (`lez-bridge/attest/follower/tests/binary.rs`), run as a job of `lez_light_client` (`modules/lez_light_client/rust-lib/src/tests_job.rs`); the runs on our public chain used a shell loop (`lc-public`, `lc-handoff`, evidence rows from 2026-11-17) |
| U4 | "an IDL … using the SPEL framework" | In | 3 | TST: the attestation program's SPEL IDL, SPEL v0.8.1 on LEZ v0.4.1 (`lez-bridge/attest/artifacts/eth_attest-idl.json`; `lez-bridge/attest/idl/tests/idl.rs`) |
| U5 | "clear, actionable error messages for all failure modes" (eight named) | In | 3 | LOC 13 typed codes, five shown on a local chain, all in native tests (`error-codes-20261117`) |
| U6 | "reference consumer programs": ERC-20 and native ETH | In | 3 | LOC both, on real Sepolia data, each refusing a replay (`statements-20261117`) |
| R1 | "Verification is deterministic" | In | 1 | TST |
| R2 | "read-only with respect to consumer state" | In | 1 | TST |
| R3 | "remains valid indefinitely" through rotations | In | 1 | TST |
| R4 | "Committee handoff tracking survives interruption" | In | 1, 3 | TST program and daemon: a restarted follower finishes the open job, and catches up one verified handoff at a time (`lez-bridge/attest/follower/tests/engine.rs`) |
| R5 | RPC failure: "able to resume without duplicating work" | In | 3 | TST: the follower backs off on read failures, falls through a dead beacon API and resumes without a second Begin (`lez-bridge/attest/follower/tests/engine.rs`, `binary.rs`) |
| R6 | "stating what is reused, what is rewritten, and the cost and audit-surface consequences" | In | 1, 3 | TST: the vendored Helios is upstream rev `2af9b41` plus the recorded patch, and `docs/rfp/REUSE.md` §2 names every function the patch adds or changes (`scripts/test_helios_vendor.py`); the light client's verification passes the consensus-specs light-client vectors (evidence row "Consensus-specs light-client vectors v1.6.1", branch `public-update`); the cost and audit-surface consequences REUSE.md states are not checked, nor whether r0vm-helios's audit covers our Helios revision |
| R7 | "a stalled instance resumes correctly … no gap in the verified handoff chain" | In | 3 | PUB six committee handoffs over seven days on our public chain (`lc-handoff`, `public-demo/prove/lc-7day`); LOC three-period catch-up (`catchup-20261117`); a deliberate stall on a public chain NS |
| R8 | "a duplicate or already-applied update is rejected cleanly" | In | 1 | TST |
| R9 | "checks whether an update is still needed immediately before submitting" | In | 3 | TST: the follower re-reads the store just before sending and skips an update another operator applied (`lez-bridge/attest/follower/tests/engine.rs`) |
| R10 | "defers submission by an interval it varies per instance" | In | 3 | TST: a deferral drawn per update and per operator, and a send at once when it ends (`lez-bridge/attest/follower/src/plan.rs`, `lez-bridge/attest/follower/tests/engine.rs`); the strategy document has no check |
| R11 | "Statement submissions are independent of one another" | In | 1 | TST |
| R12 | "CI must be green on the default branch" | In | 1 | TST, met on the public repository: `scripts/check-ci-green.sh jefdiesel/names-evm-bridge` passes (main 2c0c9efe, `ci.yml` and `e2e.yml` green, 2026-11-28). The private working repository's main is red since 2026-11-28 (the shell-scripts job), fixed on `l1sig-041` (not pushed), where every push job of `ci.yml` passes run by hand |
| P1 | attestation and predicate "within a single LEZ transaction" | In | 1, 3 | PUB a finality update in one public transaction, 9.3–9.6M gas (`lc-public`, `lc-handoff`; `DESIGN.md` §9.3b); LOC statements 263K cycles; LOC low participation in two steps (synthetic committee, `DESIGN.md` §9.3a) |
| P2 | "cycle count, gas cost, proof time, and proof size for each" | In | 1, 3 | PUB gas per update step (`lc-handoff`); LOC; PUB proof size: 223,047 bytes for every private transaction, read on the public Logos testnet, LEZ v0.4.1 (`public-demo/prove/private-tx-size-20261224/`) |
| P3 | "amortised per-attestation cost of sync-committee tracking" | In | 7 | TST: `docs/LC-COSTS.md` P3 (cost against cadence, amortised per attestation), regenerated from the two followers' logs on our public chain and checked by `scripts/test_lc_cost_model.py`; the figures themselves are not in the evidence page |
| P4 | proving "on a mid-range laptop", "including … a private transaction" | In | 4 | LOC one desktop |
| P5 | "end-to-end attestation latency" breakdown | In | 7 | TST: `docs/LC-COSTS.md` P5, the breakdown recomputed from the `lc-public` follower's log and checked by `scripts/test_lc_cost_model.py`; one timed run from an Ethereum state change to a consumer's statement NS |
| P6 | "compute resources … of any off-chain component" | In | 1 | LOC updater; TST: `docs/LC-COSTS.md` P6 gives the follower's CPU, RAM and time from a run record, checked by `scripts/test_lc_cost_model.py` |
| P7 | state growth "over one and five years" | In | 7 | TST: `docs/LC-COSTS.md` P7, the one- and five-year projection regenerated from the store and anchor sizes and checked by `scripts/test_lc_cost_model.py` |
| P8 | "cycle-count delta" to "a hypothetical native precompile" | In | 1 | TST |
| P9 | "No action's cycle count or gas cost scales with accumulated on-chain storage" | In | 1 | TST: a fixed-size store, and over every logged update of both followers gas shows no trend (`docs/LC-COSTS.md` P9, `scripts/test_lc_cost_model.py`) |
| Sup1 | "deployed and tested on LEZ testnet 0.4" | In | 3, 7 | PUB: the light client is deployed on the public Logos testnet (LEZ v0.4.1) and attests Sepolia: Init, a public committee update, a public finality update and a consumer statement, re-read by `scripts/verify-evidence.sh` row `lc-041` (`docs/lc-testnet-20261224.md`, 2026-12-24) |
| Sup2 | "End-to-end integration tests … included in CI" | In | 7 | LOC in CI: `.github/workflows/e2e.yml` on every push to main ([run 46157619959](https://github.com/jefdiesel/names-evm-bridge/actions/runs/46157619959)): light client from recorded Sepolia fixtures (finality update, committee handoff, storage proof, refusals; updates as private development-receipt transactions), the bridge round trip and local security cases on a local rc3 chain and anvil, MockVerifier; on LEZ testnet 0.4 NS (live; nothing of ours deployed there) |
| Sup3–5 | docs: core module, "Recommended Consumer Pattern", CLI and operators | In | 7 | TST: the core module's calls and every consumer query in `docs/rfp/LIGHT-CLIENT-SPEC.md` §11, every typed code in the Recommended Consumer Pattern (§9), every attest CLI and follower command and setting in the operator documents (`scripts/test_docs.py`, the Sup3, Sup4 and Sup5 tests); `docs/rfp/LIGHT-CLIENT-SPEC.md` §7–§9, §11, `docs/rfp/OPERATORS.md` |
| Sup6 | "trust assumptions document … the cost of the attack it admits" | In | 7 | TST: a section for each point the RFP lists (`scripts/test_docs.py::test_rfp021_sup6_trust_document_covers_each_listed_point`); `docs/rfp/SECURITY-AND-TRUST.md` (§5.3 gives the seat probability, not an ETH cost of the attack) |
| Sup7 | "Document the operator role" | In | 3 | TST: the operator-role points covered, and the documented cadence equal to the follower's default (`scripts/test_docs.py::test_rfp021_sup7_operator_role_points_and_cadence_match_the_follower`); `docs/rfp/OPERATORS.md` §1–§2 |
| Sup8 | "independent third-party security audit"; report published | Desc: Logos procures; we support (M8) | 8 | NS |
| Sup9–10 | catalog, "logos-modules-release-action" | In | 5 | NS: `scripts/check-catalog.py lez_light_client` fails, the module is not in the catalog (on `l1sig-041`, not pushed) |
| Sup11 | "design decision log in repo" | In | 1 | TST: every entry has its parts (`scripts/test_docs.py::test_rfp021_sup11_decision_log_entries_complete`); `docs/DECISIONS.md` |
| VS1 | "reject a fabricated chain … exercised explicitly" | In | 1 | LOC; TST |
| VS2 | the six named rejection cases | In | 1 | LOC E03, E07 and 341 of 512 refused on local chains (branch `public-update`); TST |
| VS3 | no verification "through a ProgramId held in mutable account state" | In | 1 | PUB immutable deploys on our public chain (v6 record) |
| VS4 | "failure modes that follow from a compromised or colluding sync committee" | In | 7 | TST: the documented ways to bound a colluding committee exist in code, and the designed-only ones are not called built (`scripts/test_docs.py::test_rfp021_vs4_colluding_committee_bounds_exist_in_code`); `docs/rfp/SECURITY-AND-TRUST.md` §5.3 |
| VS5 | docs state "the trustless verification model" | In | 7 | TST: both state the trustless model and the liveness-only role of every off-chain participant (`scripts/test_docs.py::test_rfp021_vs5_user_and_developer_docs_state_trust_model`); `docs/rfp/USERS.md` §1, `docs/rfp/LIGHT-CLIENT-SPEC.md` ("The trust model in short", §9) |
| VS6 | "accepted on proof validity alone" | In | 1 | PUB (`lc-handoff`, a throwaway account with no role) |
| Soft1–4 | recorded-statement account, batching, historical state, richer predicates | Desc: not offered | — | NS |
| Soft5 | "Operator incentive" | In | 3 | DES. Branch `lc-incentive`: payout rules TST |
