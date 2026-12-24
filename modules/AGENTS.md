# AGENTS.md: LEZ Bridge mini-app and core module

For coding agents (and people in a hurry). Last checked: 2026-12-23 (branch `bridge-041`, app rounds 11-19: a v8 bridge's private claim built natively with no developer CLI, checked against the real Sepolia vector `lez_bridge/rust-lib/testdata/attested-claim-v1.json` and the tampered proofs `lez_bridge/rust-lib/testdata/eth/attested/proof-negatives-v1.json`; the RFP-021 light client read natively from LEZ; LEZ block reads and the send-back scan survive a slow node (transient errors, smaller ranges, no waits under the module lock); short outages clear by themselves); before that 2026-11-17 (branch `bridge-code-merge`: the operator's steps for a new vault, `NAMES-SEND-BACK.md` §9.4, rehearsed; a light-client (attested) bridge can be added but not claimed on from the wallet; Add a bridge run on a test Basecamp, §9.7; before that branch `bridge-deployment-code`: bridge deployments as data, the bridge code `logosbr1…` (`bridge_code.rs`), the calls `bridges`, `bridge_code`, `bridge_check`, `bridge_add`, `bridge_use`, `bridge_remove` (`bridges.rs`), every send-back and claim job read on its own deployment, `NAMES-SEND-BACK.md` §9; before that branch `settle`: `send_back_settle`, the settlement service's offer on `send_back_plan` and its stages on `send_back_status`; before that branch `v5-live`: v5 is the default deployment, no release delay; v4 an earlier vault; before that branch `v4-live-2`: each receive is read on the deployment it was made on, `deployment` on `receives`/`receive_status`, plain words when the relay no longer serves a deposit's bridge; before that `v4-live`: v4 is the default deployment, a vault that releases by proof, with its own release words; before that `receive-request`: `receive_request(id)` shows a stored deposit's code again; `compare` on `receives` and `receive_status`; v3 reads as a vault that can't pay out; before that `compare-words`).
Latest version: <!-- LATEST-URL: set when the repository is published -->

Two Logos Basecamp packages for the private Ethereum ↔ LEZ bridge (RFP-022):

- **`lez_bridge`**, the core module (Rust, `lez_bridge/rust-lib/`). It reads the bridge on LEZ
  and the vault on Sepolia, checks claim files and deposits, builds the calls the Names Wallet
  signs, hands signed claims to the bridge's relay, and keeps this install's deposits. It holds
  no key and never proves; the Names Wallet signs and proves.
- **`lez_bridge_ui`**, the mini-app (QML, `lez_bridge_ui/qml/`): the registry view, the admin
  screen, deposit planning, redeem and exits, recovery, and "Claim a deposit" from a claim file.

Claiming and "Receive from Ethereum" also live inside the Names Wallet, which hosts the core
module (below). The mini-app stays for everything else the RFP asks of a Logos mini-app.

Full detail:
- `CLI-CONTRACT.md` (every call; §8 is the relayed claim);
- `NAMES-EMBED.md` (claiming from another app: Part A today, Part B one confirmation);
- `NAMES-RECEIVE.md` (a deposit whose secret the wallet makes);
- `NAMES-SEND-BACK.md` ("Send back to Ethereum": a public account's burn, the release proof, the release code; §7 is what Names must add; §9 bridge deployments as data, the `logosbr1…` code; §9.4 the operator's steps for a new vault);
- `../DESIGN.md` §1.1 (concurrency, what replies carry, busy, the freeze fix).

The public copy of this repository does not carry `NAMES-EMBED.md`, `NAMES-RECEIVE.md` or
`tests/` yet. They are in the working repository.

## The network

| | |
|---|---|
| LEZ | 0.4 (v0.4.0-rc3), the **bridge test network**, run by this project. Not Logos's public testnet. It is reset now and then; a reset wipes every account and can change the ids below. |
| LEZ endpoint and relay | `https://lez.nameswallet.app/` (the relay's methods `bridge_relayInfo` and `bridge_relayClaim` are on the same endpoint) |
| Ethereum | Sepolia (chain 11155111), read through public RPCs with a fallback list (`lez_bridge/rust-lib/src/config.rs`) |

Deployments live in **one file**, `lez_bridge/rust-lib/deployments.json` (Sepolia side:
`../vault/DEPLOYMENTS.md`):

| Deployment | Vault (Sepolia) | Deposit desk (0.3% fee) | Bridge program (LEZ) | Token program (LEZ) |
|---|---|---|---|---|
| `bridge-test-network-v5` (default) | `0xAFbDF192434E9888Bb23DAE6f2D15Eea6246eD10` | `0xbAf1F99145D4F09c731273fc78709785dD959880` | `CuV1ctZ2qJG4wQcXP4TBudVGKzNmdoYT3DpP1veHnDMA` | `5w6nTkftFFDy8mtdpnKpZVetGQJ2WCKdhmpJsAYArbU7` |
| `bridge-test-network-v4` | `0xC2c6A059eAB928966B24FA5549d441A3B17B54Ed` | `0x25C1653888e7a4E2c35393A5656b7d1645487fd5` | `BKXe3q5JcKeiSrKv9FUBjZw3AowbvYgyHZ3SYPgDxJBf` | `5w6nTkftFFDy8mtdpnKpZVetGQJ2WCKdhmpJsAYArbU7` |
| `bridge-test-network-v3` | `0x26af59855b99a8af199361289A5Ed6088729E60E` | `0x6b7F38D05751b1ed432a0A0d377A63cFB8c4DBc5` | `4eaeK3yiqATXhpCEYEFMMtjUn1bS7HLxPwfrH31mXCvr` | `5w6nTkftFFDy8mtdpnKpZVetGQJ2WCKdhmpJsAYArbU7` |
| `bridge-test-network` (v2) | `0x8C8b2664De28e5287158db4DB65D448638871b74` | `0x77E37E1D6e886d8fb988496B9c2EfF3E78e27DF2` | `JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7` | `3gF78HRJNCfabkWFiszahVVacq181aU8SSGua8Cj9ZE4` |

v5 is the default since 2026-11-15 (evening): v4's design with no release delay; its note: "Withdrawals back to Ethereum are checked by proof on Ethereum." v4 stays listed as "An earlier test vault: withdrawals work, with a one-hour wait." Before v5, v4 was the default (2026-11-15). Its vault checks update and release proofs on Ethereum with RISC
Zero's Groth16 verifier 3.1.0, behind an update gate; `release: "proof"`. Its note: "Withdrawals back
to Ethereum are checked by proof on Ethereum. The first proofs are being set up; until then a burn
waits." `release` / `exits` / redeem `blocked` give that note and the order of a payout: a proved
update, then the release proof, then the delay (test `the_v4_vault_says_it_releases_by_proof`).

v3 and v2 stay selectable: `use_deployment("bridge-test-network-v3")` and
`use_deployment("bridge-test-network")`. Neither pays anything out on Ethereum: v2's update image is a
placeholder; v3 was deployed with its outbound
starting state (`g2State`) at zero, so no update can start from it (`../vault/DEPLOYMENTS.md`).
Deposits on both can be claimed on the bridge test network. In `deployments.json` v3 has
`release: "never"` with `release_note` (the one line the apps show) and `release_detail` (the
why); the module gives them as `config().notices.release`, `registry().vault.release_note` /
`release_detail` and in `release` / `exits` / redeem `blocked`, and the mini-app shows them. The
`operator` release kind stays in the code for a later vault; no deployment uses it.

## Rules for agents

- **Never put a private key, seed phrase, wallet file, claim file, claim key (`claimKey`),
  master secret (`masterSecret`) or deposit secret in a prompt, a log, a commit or an issue.**
  A claim file holds two secrets: pass it to the module by path, never paste its text into
  your context.
- **A deposit code is public** (`logosdep1…`, and its `https://nameswallet.app/bridge/#…` link):
  it holds the commitment, never the secret. Sharing it is fine.
- **Never send a transaction or propose a call to a wallet without showing the person first.**
  The calls under "Needs a person" make a request in the Names Wallet, or start a deposit or
  claim. Show what the module answered (amount, account, fee, the "Not private" notice) and let
  the person decide.
- **Reads are safe:** the calls under "Read-only" sign nothing, send nothing and ask no wallet.
- **Busy versus no answer:**
  - `{success: false, busy: true}` means nothing happened. Ask again with a short backoff
    (2, 4, 6 s).
  - No answer at all (a timeout) means the call may have been taken. Look first, through
    `relayed_claims` or the Names app. Never re-propose blindly: after an unanswered proposal the
    module answers `needs: "uncertain"` until the person has looked.

## Build and install

On a build host with Nix:

```sh
modules/build-lgx.sh <out dir> both    # the module, then the mini-app against it; "module" for the module only
```

The script writes the build identity into build-id.txt beside `lez_bridge/rust-lib/Cargo.toml`: this checkout's
short git commit (`-dirty` with local changes) and the UTC date. It builds a copy of the sources,
because Nix builds a git checkout from its tracked files only. A pure Nix build without `build-id.txt`
(such as `logos-modules-release-action`) falls back to `v<CARGO_PKG_VERSION>` / `release` (`lez_bridge/rust-lib/build.rs`).
Known limit: catalog builds are told apart by version only, so a `force_build` republish of the same
version reports the same build id. Bump the version for every catalog release.

Checks on a built plugin:
- `grep -a lez-bridge-scaffold-try-lock=3` shows the scaffold fix (a call that arrives while
  another waits answers "busy" instead of freezing the module). `config().scaffold` says the same
  at run time.
- `grep -a lez-bridge-build-commit=` shows the commit.

**Telling builds apart:** `config().build` is `{commit, built, version}`, and `features` lists
`build_id`. After an update, read `config().build.commit`: when it shows the new commit, the
running module is the new one. `version` alone is not enough; it stays 0.1.0 across builds.

**Install in Basecamp 0.3.2** (no restart needed):
1. Open Package Manager: the cube icon, then **Install Local Package**.
2. Install the **module** `.lgx` first, then the mini-app `.lgx`. "Unsigned" is expected.
3. Open "LEZ Bridge" from the launcher.

After the Names Wallet is reinstalled in a running Basecamp, an older module build can freeze
(builds before the scaffold fix). In the Module Inspector, unload LEZ Bridge, then unload Names,
then open both again.

## The module's calls

From QML: `logos.callModuleAsync("lez_bridge", method, [strings…], callback, timeoutMs)`. Every
argument is a string. Every reply is `{success, value, error}` as JSON text. **Basecamp 0.3.2
encodes it twice**: parse up to twice (`lez_bridge_ui/qml/logic.mjs` `unwrap`). A reply without
`success` comes from Basecamp's bridge (`timeout`, `Module not connected`, `Method not found`).

### Read-only (sign nothing, send nothing, ask no wallet)

| Call | Reply (`value`) |
|---|---|
| `config()` | Settings, the deployment, `features` (what this build answers), `notices.not_private` (the words before a public-account receive), `notices.release` (`{text, detail}`: the deployment's own words about paying out, v4's or v3's; null for a deployment without them), `scaffold`, `build` (`{commit, built, version}`) |
| `registry()` | Tokens with denominations (`tokens[].denoms[]`: `index`, `value`, `text`, fees), caps, freeze state on both sides, release delay. Reads both chains: once per screen, not a poll. |
| `plan_deposit(token, amount)` | A split of an amount into denominations, with fees and anonymity sets |
| `receives()` | This install's wallet-made deposits with the stage `receive_status` last saw, each with `compare` and `deployment` (`{id, label, current, network}`, the deployment the deposit was made on; `null` + `deployment_problem` for one from an older build); no chain read |
| `receive_status(id)` | `{stage: requested\|deposited\|final\|claimable\|claimed\|unknown, text, confirmations, final_in_min, leaf, block, claimed_block, compare, deployment, relay, action, reads}`, read on the deployment the deposit was made on (`unknown` + `action: "recover"`: an older build kept none; nothing read). For a 60 s poll; no wallet call. |
| `receive_request(id)` | A stored deposit's code again, for a receive made in an earlier session: `{id, request, link, request_url, request_qr, compare, symbol, denom_text, amount_text, chain_id, vault, deployment, stage, text, …}`. Rebuilt from the stored deposit, byte for byte the first reply's code; no wallet call, no secret, no chain read. Refused for an unknown id, or a deposit from an older build that kept no vault (`recover` fills it in): never a guessed code (`NAMES-RECEIVE.md`). |
| `relayed_claim_check_with(claim, "{\"wallet_hint\":false}")` | The six checks of a claim file (path or text): `{ok, id, deposit, relay, checks[], privacy, …}` or `{ok: false, error: {code, message}}`. Nothing proposed. |
| `relayed_claim_status(job)` | `{state, phase: approve\|relay\|confirm\|done, note, tx, block, result, error, needs}`. Poll every 2.5 s, one call at a time. It moves the job on (it may hand a signed claim to the relay); it proposes nothing new. |
| `relayed_claims()` | Every claim job, newest first |
| `send_back_link()`, `send_back_check(code)`, `send_backs()`, `send_back_status(id)`, `send_back_release_code(id)` | Send back to Ethereum (`NAMES-SEND-BACK.md` §5): the page link, a withdraw-to code's address and words, the list, the stages read from LEZ and Sepolia (60 s poll), the `logosrel1…` code. No secret in any reply. |
| `send_back_build(id)` | The burn as the relayed call the Names Wallet signs (golden vector `lez_bridge/rust-lib/testdata/public-burn-v1.json`) |
| `bridges()`, `bridge_code(id)` | The bridge new receives and send-backs use and the list to choose from (built in, added), each with its vault and four words; a listed bridge's `logosbr1…` code. No chain read. |
| `bridge_check(code)` | A pasted bridge code, decoded and checked on Sepolia (this module's RPCs) and on its LEZ endpoint (`NAMES-SEND-BACK.md` §9.2): `{ok, id, builtin, label, vault, words, words_text, checks[], error}`. Stores nothing. |
| `lez_blocks_status()` | Status of this deployment's LEZ bridge-blocks cache (`{state: "reading"\|"done"\|"error", progress: {scanned, total, next_block, last_block, target_block, message, waiting, calls, retried}, error}`): `progress.waiting` is `null`, `{reason: "rate_limited", seconds}` (remaining 429 pause, rounded up), or `{reason: "other_bridge"}`; `calls` and `retried` count `getBlockRange` calls and retried ranges since the worker started. There is **one background reader for the whole module**: asking for deployment B while A runs stops A at its next safe point (no new starts, drains in-flight calls, applies in order, saves cache) before starting B, and A's next status answers `"reading"` with its saved progress and `waiting: {reason: "other_bridge"}` until asked for again (resuming from `next_block`). One module-wide pacer caps every `getBlockRange` caller in the module (the background reader, foreground `plan_redeem`/`redeem` top-ups, and send-back scans) combined at <= 3 `getBlockRange` calls in flight, starts >= 500 ms apart (<= 2 starts/s), and a shared 429 pause (`Retry-After` clamped to `1..=60` s, default 10 s). Reads the tip and starts the reader when > 500 blocks behind; answers `"done"` within 500 blocks; answers from shared state while running without waiting for the cache lock. Public chain data only; no wallet call. |
| `admin_eth_plan(action_json)` | Plans an Ethereum vault admin transaction (`{op, …}` for all 21 v8 vault ops): validates inputs before any read, checks instant vs. timelock against the vault via `eth_call` (`from` = role address), and returns `{op, kind: "instant"\|"scheduled", from, from_address, from_text, steps: [{step, to, value, data, text}], execute_step?, action_id?, eta?, text}` for the person's own Ethereum wallet. Never holds a key, signs, or sends. |
| `admin_eth_pending()` | Reads `ActionScheduled`, `ActionExecuted`, and `ActionCancelled` logs from the vault since the deployment's start block, re-checks `scheduledEta(id)` on-chain for waiting/ready entries, and lists each action with decoded plain-language params, eta, state (`waiting`, `ready`, `expired`, `executed`, `cancelled`), `execute_step` (when ready), and `cancel_step` (for freezer/admin). Read-only; no wallet call. |
| `deposits()`, `holdings()`, `accounts()`, `jobs()`, `job(id)`, `exits()`, `admin_status()`, `privacy_report(choices)` | The mini-app's other views (`CLI-CONTRACT.md`). `admin_status()` lists both LEZ ops and available Ethereum ops (with who must send each, `admin_delay_s`, `reclaims_frozen`, and `fee_recipient`). `holdings` and `accounts` ask the wallet for its accounts. |

### Needs a person (makes a wallet request, or starts something)

| Call | What it does |
|---|---|
| `make_deposit_request(token, denom_index, account)` | A private-account deposit code. The first time, it asks the wallet for this app's values (`needs: "secret"`). The reply's `compare` is what the person checks against the deposit page: `first`/`last` (6 hex digits each), `text`, and `words` (4 words) / `words_text` (joined with " · "); below. |
| `make_public_deposit_request(token, denom_index, "Public/<id>", "true")` | A public-account deposit code. Show `config().notices.not_private` first; without `"true"` it is refused. Same `compare` as above. |
| `relayed_claim_check(claim)` / `relayed_claim_check_deposit(id, options)` | The checks. `_check_deposit` re-derives the claim key through the wallet (`needs: "secret"` until granted). |
| `relayed_claim(check_id, options)` | Gates (connect, add an account, declare the programs once), then proposes the claim. The person approves in the Names app. |
| `relayed_claim_build(check_id)` / `relayed_claim_submit(check_id, tx)` | For a host that signs itself (`NAMES-EMBED.md` Part B). The build's `call.message` holds the claim key. |
| `send_back_plan(token, denom_index, "Public/<id>", code)` | Derives the exit secret through the wallet (`needs: "secret"` the first time) and stores the exit (its index, never the secret); refused on a vault that can't release |
| `send_back_burn(id, options)` / `send_back_submit(id, tx)` | Proposes the burn to Names (`needs: "names_update"` until Names has §7) / hands a signed burn to the relay (`bridge_relayBurn`) |
| `send_back_settle(id, options)` | Hands a recorded send-back to the bridge's settlement service, which proves, wraps and releases (`NAMES-SEND-BACK.md` §4a): the local receipt, or the exit secret only with `{"consent":true}` after the person read `settle_offer.consent_text` (on `send_back_plan` and `send_back_status`) (`needs: "consent"` otherwise); `send_back_status` then follows it |
| `send_back_witness(id)`, `send_back_prove(id)`, `send_back_seal(id, seal)`, `set_release_prover(argv)` | The release proof's inputs (secret in a 0600 file, paths only in the reply); the helper prover as a job; the Groth16 seal (checked with a read-only `verify` on Sepolia); the helper's argv |
| `send_back_recipients(account)` / `send_back_forget(account, address)` | Ethereum addresses this computer sent back to before (kept once a burn is handed to the relay; `NAMES-SEND-BACK.md` §3.1b) / forget one. `send_back_check` and `send_back_plan` also take a checksummed `0x…` address instead of the page's code; for one, `send_back_check` also reads its `history` (transactions sent from it, balance) through the module's Sepolia RPC (§3.1a) |
| `bridge_add(code, options)`, `bridge_use(id)`, `bridge_remove(id)` | Checks a bridge code again and keeps it (`<data>/bridges.json`, 600; `{"use": true}` also chooses it); chooses the bridge NEW receives and send-backs use (stored deposits, send-backs and claim jobs keep their own); forgets an added bridge nothing names (§9) |
| `relayed_claim_cancel(job)`, `relayed_claim_forget(check_id)` | Cancels a claim waiting for approval; drops a checked claim from memory |
| `wallet_connect()`, `wallet_request(id)`, `wallet_request_now(id)` | Asks for access; follows a request (`wallet_request` for the 2.5 s timer poll respecting the unreachable cooldown; `wallet_request_now` for the person's "Check now" button, clearing the cooldown first) |
| `claim(id, options)`, `redeem(plan_id, options)`, `release(exit_id, relayer)` | Private claim, burn, release (in Names mode, `plan_redeem` and `redeem` sync the bridge's LEZ block cache natively with `reading` progress, check on-chain config/freezes/denoms and duplicate exit commitments, and build/propose the burn without the CLI; dry runs in CLI mode unless proving is set up) |
| `admin_action({op, …})` | `freeze`, `unfreeze`, `set_sponsor`, `fund_float`, `register_token` as LEZ dry runs (sends are off in this build); Ethereum-side `eth_*` ops delegate to `admin_eth_plan` and return the same `{op, kind, from, steps, text}` plan shape for the person's Ethereum wallet |
| `use_deployment`, `set_eth_rpc`, `set_eth_proof_rpc`, `set_sequencer`, `set_cli`, `set_wallet_mode`, `set_fixtures`, `import_deposit` | Change settings or local data |

A `needs` reply is `{needs, request: {request: <id>, state, …}, message}` and always carries a
request the wallet really made. Anything else is an error with words that say what to do.

**The compare words** (`compare.words`, `compare.words_text`; on the two deposit request calls, in
both wallet modes, through `deposit_reply` in `lib.rs`, and on `receives`, `receive_status` and
`receive_request`, all from `compare::json`):
`h = SHA-256(ASCII "logos-bridge/compare/v1" | 32 commitment bytes)`; the first 44 bits of `h`,
big-endian, are four 11-bit indexes (bits 0-10, 11-21, 22-32, 33-43) into the BIP-39 English list
(index 0 = `abandon`); `words_text` joins them with space, U+00B7, space. Fixed: the deposit page
computes the same (`web/deposit/src/lib/compare-words.js`). Code `lez_bridge/rust-lib/src/compare.rs`;
the list `lez_bridge/rust-lib/data/bip39-english.txt` (unchanged, MIT, SHA-256 `2f5eed53…24dbda`,
embedded at build; notice beside it); vectors `../web/deposit/test/vectors/compare-words-v1.json`
from `tools/make-compare-words-vectors.py` (python3, independent of both).

## Inside the Names Wallet

The Names app declares `lez_bridge` as an optional dependency, and Basecamp starts the module when
Names opens. Names bundles only the module. The mini-app need not be installed for that.

- The module needs no setup. With no settings file it uses v5. Settings → Bridge in the Names app
  chooses another (`bridge_use`) or adds one from its `logosbr1…` code (`bridge_add`); nothing stored
  moves with that choice (`NAMES-SEND-BACK.md` §9).
- It has **no timer**. A claim job moves only while someone calls `relayed_claim_status`, and
  `receive_status` reads only when called. The host's screen polls, one call at a time.
- The wallet keys every request to the app `lez_bridge`, whoever calls the module. A grant or
  declaration made once stays.

## Tests

| What | Where | Needs |
|---|---|---|
| Module unit tests | `cd modules/lez_bridge/rust-lib && cargo +1.98.1 test -j 4` | The build host, with the Logos Rust SDK staged beside `rust-lib` as logos-rust-sdk-src (see `../AGENTS.md`) |
| Mini-app logic | `node modules/lez_bridge_ui/logic.test.mjs` | Anywhere |
| Pasted-address vectors | `python3 -I modules/tools/make-withdraw-address-vectors.py (not published) modules/lez_bridge/rust-lib/data/bip39-english.txt > web/deposit/test/vectors/withdraw-address-v1.json`; read by `withdraw.rs` and `web/deposit/test/withdraw.test.mjs` | Anywhere |
| Bridge code vectors | `python3 -I modules/tools/make-bridge-code-vectors.py (not published) modules/lez_bridge/rust-lib/data/bip39-english.txt > web/deposit/test/vectors/bridge-code-v1.json`; read by `bridge_code.rs`, `tests_bridges.rs` and `web/deposit/test/bridge-code.test.mjs` (the live v5 and v4 codes: both lists must encode to them) | Anywhere |
| Compare words vectors | `python3 -I modules/tools/make-compare-words-vectors.py (not published) modules/lez_bridge/rust-lib/data/bip39-english.txt > web/deposit/test/vectors/compare-words-v1.json`; read by `compare.rs` (module tests) and `web/deposit/test/compare-words.test.mjs` | Anywhere |
| `tests/e2e-names-relayed.sh` | "Claim a deposit" end to end | Throwaway chains on the build host (anvil, a loopback rc3 chain, its own relay), the Names module lgx and its CLI |
| `tests/e2e-receive-public.sh` | "Receive from Ethereum" on the public network | A fresh throwaway Names wallet; someone makes the Sepolia deposit from the code it prints |
| `tests/repro-names-reload.sh` | The freeze after a names reload | An isolated logosctl session; `UNLOAD=1` |
| `tests/logosctl-e2e.sh` | The module over Logos Core IPC | A local sequencer |
| `../scripts/judge-demo.sh` | The whole bridge from a clean clone | Linux or macOS arm64 (`../AGENTS.md`) |
| Attested claim vector | `python3 -I modules/tools/make-attested-claim-vector.py (not published) > modules/lez_bridge/rust-lib/testdata/attested-claim-v1.json` (from the recorded Sepolia files in `lez_bridge/rust-lib/testdata/eth/attested/`); read by the module's `attested.rs`/`tests_v8.rs` and by the CLI's `attested_claim_vector_tests` (which also checks `recipient_one_time` against LEZ v0.4.1's `AccountId::blinded`) | Anywhere (stdlib) |
| Tampered proofs | `python3 -I modules/tools/make-attested-proof-negatives.py (not published) --verdicts <file>`: 15 cases from the vector's real `eth_getProof`, with the bridge's own verdicts (`check_attested_root`, CLI test `the_bridges_verifier_judges_the_proof_negatives`); the module's trie check must agree case by case | The CLI build for the verdicts |

Mini-app renders: `lez_bridge_ui/tools/render.py`, offscreen, from `fixtures/v2-demo/`.

## What was checked, and how

| What | How | When |
|---|---|---|
| A claim from the Names Wallet, from a claim file, into a public account, the relay paying | Run on the bridge test network: LEZ block 5249 | 2026-11-14 |
| A deposit code made by the wallet's secret, deposited through the v3 desk, `receive_status` to claimable, claimed through the relay into a never-funded account, the repeat refused, recovery from the wallet | Run on the public network: Sepolia block 12136637, LEZ block 6054; transcript `tests/e2e-receive-public-20261114.log` | 2026-11-14 |
| The module freezing after a names reload, and its fix | Reproduced and checked in an isolated logosctl session (`tests/repro-names-reload-20261114.log`). Busy answers inside a nested call: unit tests only. | 2026-11-14 |
| `grant_add_account` (adding an account to an existing access), Part B build/submit, the busy and no-answer rules, `needs` always carrying a request | Unit tests only, against a stand-in Names module | 2026-11-14 |
| Private claims from the module | Never run on v3 (needs a proving run) | — |
| A v8 private claim built natively (no CLI) | The whole call compared byte for byte with `attested-claim-v1.json`; the header and proof fetched live from public Sepolia RPCs rebuilt the vector's exact bytes (temporary ignored test, reverted); the trie check agrees with the bridge's verdicts on all 15 tampered proofs; mutation checks on the anchor, nullifier, commitment, float, freeze, root and trie checks. Not yet run against a deployed v8 bridge (none is deployed) | 2026-12-23 |
| The light client read natively from LEZ | Against the soak chain's RFP-021 store, seconds apart from the CLI's `attest show`: same updates, slot, root and anchor | 2026-12-23 |
| LEZ block reads on a slow node | The bridge test network's node (block store on a busy USB disk: one 100-block read 8 s, three at once over 60 s): journey `11-redeem-blocks` failed before rounds 15-16 and passed after them (34 s, then 48 s) | 2026-12-23 |

Keep this file current. When a command, an id, a call or its reply changes, change it here in the
same commit.
