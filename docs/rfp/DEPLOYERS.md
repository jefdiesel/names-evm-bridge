# Standing up an independent deployment (outline)

<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

## What this document answers (the RFP's own words)

- **RFP-022 Reliability #14:** "Provide documentation in repo for the deployer journey, covering how an entity stands up
  its own independently configured deployment (Functionality #16): registering tokens, setting fees, configuring the
  admin and freeze authorities, and the finality depth."
- **RFP-022 Functionality #10:** "Documentation needs to be provided to handle registration changes with minimum impact
  for users, including delisting of a token." (§4.)
- **RFP-022 Functionality #16:** "Document how a client identifies and switches between configurations." (§5.)
- **RFP-022 Design Rationale, "Token registry and decimal normalisation":** "the wrapped LEZ mint for each token must
  document its own decimals and the exact conversion applied on mint and burn, and registration must reject any token
  whose values cannot be represented exactly in the chosen LEZ mint precision." (§3.)
- **RFP-022 Design Rationale, "Fee structure":** "Configuration proposals must specify: … Denomination … Rate …
  Collection point … Routing." (§6.)
- **RFP-022 Security #8:** "Proposals must document the migration mechanism and how in-flight deposits and burns are
  honoured across it." (§7.)

## Status

- **Outline.** The steps below are the ones we ran for vaults v4–v7 on Sepolia and our public chain
  (`public-demo/V4-PLAN.md` §2, `V5-PLAN.md`, `public-demo/RUNBOOK.md` (not published) §18, §21, `vault/DEPLOYMENTS.md`), stated
  generally. They are operator-run scripts with our paths, not a packaged deployer tool; an outside deployer has not
  followed them. The full deployer journey is M7.
- **What must happen first for a complete document:** the admin and freeze roles on RFP-001 and RFP-002 libraries
  (today our own code, deviation F10/F14); an LEZ testnet 0.4 to deploy on; the deployer UI (the mini-app's admin screen
  is TESTED only); the recommended defaults set in M4 (`DESIGN.md` §6.1a).

## 1. One deployment = one vault + one bridge program instance

- The vault and the bridge are bound to each other by `cfgId = SHA256(CFG_TAG ‖ u256(evmChainId) ‖ vault ‖ lezChainId ‖
  zoneId ‖ programId)`, derived on both sides, never supplied (`DESIGN.md` §2). `lezChainId` is the LEZ chain's Bedrock
  channel id (declared at `Initialize`; the CLI checks it, `lez-bridge chain-id`); `zoneId` is the root-source id (the
  operator stand-in or one RFP-021 light-client instance, `lez-bridge source-id`).
- A program id on LEZ rc3 is its loader header account, so the same bridge ELF deployed at a new header is a new
  program with its own config: a new deployment needs no code change (`AGENTS.md`, Conventions).
- Isolation between deployments is tested (`lez-bridge/bridge/tests/isolation.rs`, `vault/test/CrossConfig.t.sol`). One
  bridge program deployment holds one configuration; several entities means several deployments (deviation F16).

## 2. Steps (as run for v4–v7)

1. **Versions first.** `node scripts/check-versions.mjs --onchain --deployment <name>` must pass before anything is
   deployed (add `[deployments.<name>]` to `VERSIONS.toml`, copied from `v4`).
2. **One real seal per pinned image** must pass `cast call <verifier> "verify(bytes,bytes32,bytes32)"` on RISC Zero's
   bare Groth16 verifier 3.1.0 before a vault pins the image (`V4-PLAN.md` step S0). Never the 3.0.0 verifier, the
   router or an emergency stop.
3. **LEZ: deploy the bridge program** at a fresh header key: `lez-bridge deploy --which bridge --elf … --payer …`
   (immutable by default); read its ids with `program-id`, `chain-id`, `source-id`.
4. **The vault's genesis state:** `outbound_host genesis --block <tip before Initialize>` prints the non-zero
   `INITIAL_G2_STATE` (a zero genesis state can never take an update; `AGENTS.md`, Conventions).
5. **Ethereum: deploy the gate and the vault.** For v4 and v5, `vault/script/SepoliaV4.s.sol` (`run()`, then
   `configure()`; v6 and v7 used their branches' scripts) takes the
   image ids, the genesis state and the two release delays (`MIN_RELEASE_DELAY_SECONDS`, `RELEASE_DELAY_SECONDS`) as
   required inputs; a threshold-signature gate: `vault/script/SeqSigDeploy.s.sol` (the gate first, with the vault's
   predicted address). The deposit desk, if wanted: `vault/script/SepoliaDesk.s.sol`.
6. **Configure the vault** (admin): `registerToken(token, decimals, denoms, depositFees, withdrawFees, releaseDelay)`,
   `setRelayFeeMenu`, `setCaps`, `setGlobalCaps`, `setCapWeight`; then hand the roles to their holders. The constructor
   names the admin and the freezer (the deploy scripts make the deployer both). On v4–v7 the admin then sent
   `setFreezer` and `proposeAdmin` / `acceptAdmin`, which acted at once. The vault in this tree has no such setters:
   the admin queues `schedule(Action.SetFreezer, abi.encode(next))` or `schedule(Action.ProposeAdmin, abi.encode(next))`,
   sends `execute(action, params)` with the same arguments once the immutable `adminDelay` (1 hour to 30 days) has
   passed and before `ADMIN_GRACE_PERIOD` (7 days) more, and the new admin sends `acceptAdmin()`. The freezer or the admin can `cancel(id)` a queued action. Raising
   caps, lowering a cap weight or the release delay, and raising fees take the same path; tightening acts at once
   (`vault/README.md`).
7. **LEZ: wrapped definitions and initialisation.** `lez-bridge create-wrapped` (mint authority `Program(bridge)`);
   `lez-bridge init --admin … --freezer … --attestor …` (stand-in root source) or
   `lez-bridge init-attested --attest-program … --instance … --admin … --freezer …` (light-client root source), signed
   by the bridge's header account (none of the roles may be the header); then `register` per token (it refuses a
   definition whose authority is not the bridge), `set-sponsor` (≤ 50,000,000) and `fund-float`. `lez-bridge cfg-id`
   prints, sending nothing, the `cfgId` the bridge will derive at init, for the vault to hold. The program can also
   change the freezer, the attestor and the admin (`SetFreezer`, `SetAttestor`, `ProposeAdmin` / `AcceptAdmin`), add a
   denomination and deregister a token (`AdminOp` in `lez-bridge/bridge/src/lib.rs`), at once, with no timelock:
   `lez-bridge set-freezer`, `set-attestor`, `propose-admin` (then `accept-admin`, signed by the proposed account),
   `add-denomination` (the vault must list the same denomination at the same position) and `deregister-token`.
8. **Check both sides agree:** the vault's `cfgId()` equals the bridge config's (`lez-bridge show`), and
   `check-versions --onchain` passes again.
9. **Clients:** a bridge code (`web/deposit/tools/bridge-code.mjs <id>`, `logosbr1…`) for wallets to add the
   deployment; the operator's steps for a new vault in `modules/NAMES-SEND-BACK.md` §9.4.
10. **Services:** a claim relay per bridge instance, an outbound updater (the gate's submitter for an
    `UpdateGatedVerifier`; signers for a `SeqSigGate`), a light-client follower for the chosen instance
    ([OPERATORS.md](OPERATORS.md)).

**The scripted path (M7).** `deploy/deploy.sh [--send] [--env FILE] PHASE|all` runs these steps in phases `preflight`,
`attest`, `programs`, `genesis`, `vault`, `init` and `check`. It is a dry run unless `--send`: it checks what it can
read and prints every command. `ROUTE` picks the way out and the forge script: `trusted-tip` (`SepoliaV4.s.sol`),
`seqsig` (`SeqSigDeploy.s.sol`), `l1sig` (`L1SigDeploy.s.sol`: an `L1SigGate` in front of the vault, v8, not
deployed) or `failsafe` (`FailsafeDeploy.s.sol`, whose header calls it a local demo with a mock verifier). On anvil
the vault phase runs `RoundTripDeploy.s.sol` (`trusted-tip` only, a mock verifier); on Sepolia it prints the forge
command for the owner to run with his own key, and stops until `VAULT` and `USDC` are set.
`lez-bridge --network <profile> network-check` compares the chain with the network profile, read-only.
`deploy/RUNBOOK.md` (not published) is the runbook; its §9 says what ran where.

**Freezing and the failsafe on LEZ.** `lez-bridge freeze --bridge … [--eth-token …] [--mint] [--burn]` (freezer
or admin) and `lez-bridge unfreeze --bridge … [--eth-token …] [--mint] [--burn]` (admin only) set and clear the
bridge's freeze flags, per token or for everything; a flag not given is left as it is.
`lez-bridge wind-down --bridge … --from …` stops minting for good once the vault has wound down: on an RFP-021 bridge
anyone sends it with an `eth_getProof` of the vault's wind-down slot (`--proof` and an anchor); on a stand-in bridge
the attestor sends `--stand-in`. Nothing undoes it.

## 3. Decimals and conversion

A wrapped definition uses the Ethereum token's own smallest units: a claim of denomination `d` mints exactly `d` units,
a burn of `d` records an exit of `d`; there is no conversion (`DESIGN.md` §3.2, §4; two 100 dUSDC claims gave a supply of
200,000,000, a 6-decimal token, `DESIGN.md` §3.3a). The vault refuses a registration whose decimals differ from the
token's (`BadDecimals`); the LEZ bridge requires 18 for ETH. LEZ balances are `u128` (`lee/state_machine/core/src/account.rs`,
LEZ rc3), so a denomination is representable exactly if it is below 2¹²⁸; the CLI's `register` takes denominations as
`Balance` (`lez-bridge/cli/src/main.rs`, `Register`), so a larger one cannot be registered on LEZ. The program cannot
read the vault's denominations; the core module checks a bridge code's decimals and denominations against both the vault and the LEZ config before
keeping it (`modules/lez_bridge/rust-lib/src/bridges.rs`). The
ERC-20 decimals matrix (USDC, USDT, DAI, WETH) is tested on branch `erc20-path` (`docs/ERC20-PATH.md`,
`vault/test/Erc20Matrix.t.sol`). Rebasing and
fee-on-transfer tokens: the vault refuses fee-on-transfer at deposit; rebasing tokens must not be registered (policy,
not detectable, `DESIGN.md` §3.1).

## 4. Registration changes and delisting (F10)

- **Delisting:** `deregisterToken` on the vault stops new deposits; existing deposits still claim and every exit still
  releases (`test_DeregisteredTokenStillReleases`). `DeregisterToken` on LEZ keeps claims and burns working
  (`deregistered_tokens_still_claim_and_burn`). For least impact: announce it, deregister on the vault first, leave LEZ
  registered until unclaimed deposits are claimed, and keep an updater running until exits are released.
- **Denominations** are append-only on both sides (`addDenomination`; no removal), at most 8.
- **Fees and the relay-fee menu** can change; a menu change never strands an exit (`test_MenuChangeNeverStrandsExit`).
- **Release delay:** a raise applies only to exit roots recorded after it (`testFuzz_DelayChangesNeverReblock`).
- **Caps:** carried over across a window change; a cap of 0 refuses that token's deposits or releases.

## 5. How a client identifies and switches configurations (F16)

A deployment is identified by its `cfgId` and the pair (vault address + chain id, bridge program id + LEZ endpoint).
Clients keep a list (`modules/lez_bridge/rust-lib/deployments.json`, `web/deposit/src/lib/deployments.js`); a wallet adds
one from its bridge code after checking it on both chains (`bridges.rs`: `bridge_check`, `bridge_add`, `bridge_use`);
every stored deposit and exit keeps the deployment it was made on (`modules/NAMES-SEND-BACK.md` §9).

## 6. Fees (RFP-022 "Fee structure")

- **Denomination:** the bridged token. **Rate:** 0 to 2% per token and denomination (`MAX_FEE_BPS` 200), admin-set, the
  same for every deposit of a denomination. **Collection point:** on Ethereum, on top of the deposit (`depositFee`) and
  out of the release (`withdrawFee`), so LEZ balances stay whole denominations. **Routing:** `feeRecipient`
  (`DESIGN.md` §6.1, §11).
- This is a deviation from F13's "on LEZ" (`DESIGN.md` §11); the gap audit proposes a native-LEZ fee instead
  (`proposal/RFP-GAP-AUDIT-2026-11-19.md` A-2, a private file untracked in the working copy of `main`), not decided.

## 7. Migrating to a new version (S8)

Verification is fixed per vault (verifier, image ids) and per LEZ program (immutable). A change ships as a new vault and a
new bridge instance beside the old ones; the old vault stops deposits and keeps releasing against its own exit roots;
unclaimed deposits stay claimable on the old bridge; burns never move between vaults (`DESIGN.md` §10; v4 still released
beside v5). The old deployment needs its own updater for as long as exits remain.

## 8. Finality depth

- **Inbound:** Ethereum finality of the chosen light-client instance, fixed per instance (write-once); a deployment picks
  its instance. An admin-set minimum anchor age is DESIGNED (M4).
- **Outbound:** not configurable on the deployed vaults. On v4–v6 the submitter chooses the LEZ tip (our updater uses
  head − 20); on v7 the signers sign only blocks a set depth under the head (`seqsig attest --final-depth`).
- **Outbound, accredited-committee route** (v8, `L1SigDeploy.s.sol`; planned, not deployed): the deployer sets the
  depth at deploy, and it is immutable. `L1_FINALITY_BOUND_SECONDS` (at least 1 hour) is how much later in LEZ time
  every counted post of a deep checkpoint must be; `CONTEST_WINDOW_SECONDS` (at least that bound plus 6 hours) is how
  long an update waits before `finalize`; `MIN_QUORUM` (at least 2) is the floor a rotated committee's threshold must
  keep. The script and the gate refuse lower values (`vault/src/L1SigGate.sol`, `MIN_L1_FINALITY_BOUND`,
  `WATCHER_MARGIN`); the gate takes a shorter window only with `TEST_ONLY_SHORT_WINDOW` set, which the script refuses.

## Sources

`DESIGN.md` §2, §3, §6, §10, §11; `AGENTS.md`; `public-demo/V4-PLAN.md`; `vault/DEPLOYMENTS.md`;
`vault/src/BridgeVault.sol`; `lez-bridge/cli/src/main.rs`; `modules/NAMES-SEND-BACK.md` §9.
