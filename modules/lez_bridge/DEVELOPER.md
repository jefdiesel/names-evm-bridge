# LEZ Bridge Core Module — Developer Guide

This guide explains how another Logos app in Basecamp integrates the private Ethereum ↔ LEZ bridge through the `lez_bridge` core module, without using the `lez_bridge_ui` mini-app.

Every method name, parameter, JSON field, stage, error code, and message in this document reflects the code at `HEAD` in `modules/lez_bridge/rust-lib/src/`. Where a capability is not built yet, this guide states that plainly.

---

## 0. What the module is and how an app uses it

Sources: `modules/lez_bridge/metadata.json`, `modules/lez_bridge/rust-lib/src/lib.rs`, `modules/lez_bridge/rust-lib/scaffold_patch.rs`, `modules/lez_bridge_ui/metadata.json`, `modules/lez_bridge_ui/qml/Main.qml`, `modules/lez_bridge_ui/qml/logic.mjs`.

### Module metadata

`lez_bridge` is a Logos core module built as a Rust `cdylib` (`modules/lez_bridge/metadata.json`):

| Field | Value | Meaning |
| :--- | :--- | :--- |
| `name` | `"lez_bridge"` | IPC module name callers pass to Basecamp or `LogosModuleSDK`. |
| `version` | `"0.1.0"` | Module version reported in `config()`. |
| `type` | `"core"` | Headless core module; may make outbound HTTPS calls (QML UIs cannot). |
| `interface` | `"cdylib"` | Loaded as a native plugin (`"main": "lez_bridge_plugin"`). |
| `dependencies` | `[]` | No hard runtime dependencies. |
| `optional_dependencies` | `["eth_rpc_module"]` | Used only when `eth_source` is set to `"logos_module"`. |
| `concurrency` | `"single"` | Processes one IPC call at a time on a single module instance. |
| `codegen.rust.trait` | `"LezBridgeModule"` | Rust trait in `rust-lib/src/lib.rs` (76 IPC methods plus `on_context_ready`). |

The trait also declares one host lifecycle hook, `on_context_ready(&mut self, _ctx: &RustModuleContext)`, called once by the generated scaffold when the module is wired to the host. Apps never call `on_context_ready()` over IPC.

### Calling the module from QML or another core module

**From a QML app** (worked example: `modules/lez_bridge_ui`):

1. Declare the dependency in your UI module's `metadata.json` (`modules/lez_bridge_ui/metadata.json`):

```json
{
  "dependencies": [
    {
      "name": "lez_bridge",
      "version": ">=0.1.0"
    }
  ]
}
```

2. Call methods asynchronously through `logos.callModuleAsync` (`modules/lez_bridge_ui/qml/Main.qml`, `call` and `callAttempt`). Every IPC argument is a `String` because token amounts reach `1e18` and beyond, which JavaScript numbers cannot hold without losing precision. Pass structured options as JSON strings.

```qml
// modules/lez_bridge_ui/qml/Main.qml (callAttempt)
logos.callModuleAsync("lez_bridge", method, args, function(reply) {
    var r = Logic.unwrap(reply)
    if (r.ok) {
        done(r.value)
        return
    }
    if (r.transient && attempt < 3 && Logic.RETRY_SAFE.indexOf(method) >= 0) {
        // Retry read-only calls after 2 s, 4 s, 6 s on busy or module restart.
        later(2000 * (attempt + 1), function() {
            callAttempt(method, args, done, failed, timeout, attempt + 1)
        })
        return
    }
    failed(r.error)
}, timeout || 120000)
```

Real calls from `modules/lez_bridge_ui/qml/Main.qml`:

```qml
// Load settings and readiness
logos.callModuleAsync("lez_bridge", "config", [], onDone, 120000)

// Read both chains (60 s timeout)
logos.callModuleAsync("lez_bridge", "registry", [], onDone, 60000)

// Split 1,250 dUSDC into bridge denominations
logos.callModuleAsync("lez_bridge", "plan_deposit", ["dUSDC", "1250"], onDone, 120000)

// Check what a set of privacy overrides leaks
logos.callModuleAsync("lez_bridge", "privacy_report", [JSON.stringify({ flow: "claim", claim_early: true })], onDone, 120000)

// Poll a pending Names Wallet request (timer uses wallet_request; user button uses wallet_request_now)
logos.callModuleAsync("lez_bridge", "wallet_request", [requestId], onDone, 120000)
logos.callModuleAsync("lez_bridge", "wallet_request_now", [requestId], onDone, 120000)
```

3. Unwrap the reply by parsing JSON **up to twice** (`modules/lez_bridge_ui/qml/logic.mjs`, `unwrap`). Since Basecamp 0.3.2, the QML bridge serializes every module return value as JSON, so a Rust method returning JSON text arrives as a JSON string literal.

**From another Rust core module:** call `"lez_bridge"` through `LogosModuleSDK::new().plugin("lez_bridge").call_json_with_timeout(method, &args, timeout)` and parse the JSON string up to twice (the same pattern `wallet.rs` `decode` uses when calling `names`).

**From `logosctl`:** `logosctl` converts numeric-looking arguments into JSON numbers, so prefix numeric strings with `str:` (for example `logosctl --json call lez_bridge set_eth_rpc str:11155111 https://sepolia.gateway.tenderly.co`, see `modules/tests/logosctl-e2e.sh`).

### What every answer looks like

Every IPC method returns a JSON string (`lib.rs`, `reply`):

```json
{
  "success": true,
  "value": {},
  "error": null
}
```

When a call fails at the top level:

```json
{
  "success": false,
  "value": null,
  "error": "why, in words a person can act on"
}
```

In fixture mode (`set_fixtures()` or `LEZ_BRIDGE_FIXTURES`), the module adds `"fixture": true` to the top-level object (`lib.rs`, `Bridge::fixture`).

Several read/check and job methods return `"success": true` with an inner structured `error` object (`{ "code", "message" }`, plus optional `"local_only"`) inside `value` when the check itself ran and found a domain refusal (`claim_plan()`, `job()`, `relayed_claim_check()`, `relayed_claim_status()`, `bridge_check()`, `send_back_check()`). See Section 5 for the full error-code catalogue.

### Concurrency rule: one call at a time

`metadata.json` sets `"concurrency": "single"`. At build time, `build.rs` runs `scaffold_patch.rs` to replace all three `INSTANCE.0.lock()` sites in the generated provider scaffold with `INSTANCE.0.try_lock()` (verified by `tests_scaffold.rs::the_generated_scaffold_takes_its_lock_with_try_lock_at_all_three_sites`).

If a second call arrives while another call holds the lock (for example, through a nested Qt event loop while waiting on `names`), the dispatch returns immediately **before any module code runs** (`lib.rs`, `scaffold_busy::answer`):

```json
{
  "success": false,
  "busy": true,
  "value": null,
  "error": "The LEZ Bridge is busy with another call; nothing was done. Ask again in a moment."
}
```

`"busy": true` always means nothing was read, written, or sent. Safe callers queue or retry after a short delay. Do not fire overlapping timers against `lez_bridge`; serialize polls with in-flight booleans as `Main.qml` does (`depositsPolling`, `holdingsPolling`, `needsPolling`, `jobPolling`, `rcPolling`).

If a previous call panicked and poisoned the instance lock, the scaffold refuses every subsequent call without taking over the corrupted state (`scaffold_busy::stopped`, verified by `tests_scaffold.rs::the_busy_answer_is_the_usual_envelope`):

```json
{
  "success": false,
  "value": null,
  "error": "The LEZ Bridge module stopped after an internal error; unload it and load it again (or restart Basecamp) to use it again."
}
```

---

## 1. Setup

Sources: `modules/lez_bridge/rust-lib/src/config.rs`, `modules/lez_bridge/rust-lib/deployments.json`, `modules/lez_bridge/rust-lib/src/bridges.rs`, `modules/lez_bridge/rust-lib/src/eth.rs`, `modules/lez_bridge/rust-lib/src/wallet.rs`, `modules/lez_bridge/rust-lib/src/lib.rs`, `modules/lez_bridge/rust-lib/src/admin_eth.rs`.

### Settings and readiness calls

| Call | Arguments | Purpose |
| :--- | :--- | :--- |
| `config()` | none | Returns current settings, active deployment, `ready`, `features`, `scaffold`, `build`, `notices`, and `lez_network`. |
| `set_eth_rpc(chain_id, url)` | decimal chain id, `http://` / `https://` URL | Sets Ethereum JSON-RPC for `chain_id`, clears chain caches, and probes `eth_chainId` immediately. |
| `set_eth_proof_rpc(chain_id, url)` | decimal chain id, `http://` / `https://` URL | Sets archive RPC for historical `eth_getProof`; refuses `publicnode.com` on Sepolia (`11155111`). |
| `set_eth_source(source)` | `"rpc"` or `"logos_module"` | Switches Ethereum reads between direct HTTPS JSON-RPC and Basecamp's `eth_rpc_module`; clears caches. |
| `eth_module_status()` | none | Read-only probe of `eth_rpc_module` for the active chain (loaded, configured, verified proxy, head block). |
| `set_sequencer(url)` | `http://` / `https://` URL | Sets local LEZ sequencer URL for developer CLI calls (`loopback` required for wallet CLI ops). |
| `set_cli(program, wallet_dir)` | absolute paths | Sets the `lez-bridge` binary and `LEE_WALLET_HOME_DIR` (must contain `storage.json`). |
| `use_deployment(source)` | built-in name, file path, or JSON | Switches active deployment profile. |
| `set_fixtures(dir)` | folder path or `""` | Enables or disables fixture mode (`dir` must contain `registry.json`). |
| `set_wallet_mode(mode)` | `"names"` or `"cli"` | Switches between Names Wallet mode and developer CLI wallet mode. |
| `set_release_prover(argv_json)` | JSON string array or `"[]"` | Configures local outbound release prover command (`argv[0]` must be an executable absolute path). |
| `set_payout_service(url)` | an http or https address, or `""` | The payout service's own JSON-RPC address (`config.json["settle_rpc"]`), apart from the LEZ endpoint; empty: the deployment's `settle_rpc`. Answers `{settle_rpc, in_use}`. |

Additional read and admin calls available after setup:

| Call | Arguments | Purpose |
| :--- | :--- | :--- |
| `registry()` | none | Reads Ethereum vault, LEZ bridge config, attestation/light client, and committee gate (30 s cache). On a bridge that pays out by proof, `payout_helper` is `{ here, reason }`: whether this computer can make that proof; say `reason` before a deposit too. |
| `registry_refresh()` | none | `registry()` read again now (only an answer under 2 s old is reused): for a Refresh or "Check again" button, never a poll. |
| `accounts()` | none | Lists wallet accounts, private accounts sorted first, with `suggested` pre-selected. |
| `holdings()` | none | CLI mode: background-refreshed wrapped token balances (60 s fresh window). Names mode: returns note pointing to the Names app. |
| `privacy_report(choices_json)` | `{flow, <override>: true, ...}` | Returns `level` (`"private"`, `"reduced"`, `"exposed"`), `always_public`, `stays_private`, `weakened_by`, and `privacy_delay`. For a claim, pass `recent_others` (from the deposit's row in `deposits()`: deposits of this amount by others in the last 48 h); `crowd` then is `{recent_others, window_h, small, text, guess}`, where `guess` is `{others, window_h, now_pct, wait_pct, assumes}` (null / `crowd: null` when `recent_others` is unknown). **`level: "private"` only means that no choice adds a public link: show `crowd.text`, and never call a claim private because of it.** |
| `admin_status()` | none | Lists Ethereum and LEZ roles, whether the CLI wallet holds admin/freezer keys, and available operations. |
| `admin_action(action_json)` | `{op, ...}` | Runs a LEZ admin op (`freeze`, `unfreeze`, `set_sponsor`, `fund_float`, `register_token`) as a dry-run CLI job, or delegates `eth_*` ops to `admin_eth_plan()`. |
| `admin_eth_plan(action_json)` | `{op, ...}` | Builds unsigned Ethereum vault admin transaction steps (`instant` vs timelocked `schedule`/`execute`). |
| `admin_eth_pending()` | none | Lists scheduled, ready, expired, executed, and cancelled vault timelock actions from vault logs. |

### Deployment profiles and bridge codes

Built-in deployments live in `modules/lez_bridge/rust-lib/deployments.json` (embedded at compile time by `config.rs`). On a fresh install with no `config.json`, the default is **`sepolia-v9`**, the only one that takes deposits:

| Built-in `name` | Release mode | LEZ endpoint & relay | Notes |
| :--- | :--- | :--- | :--- |
| `sepolia-v9` | `"proof"` | `https://testnet.lez.logos.co` (`relay: "rpc"`) | Default. Sepolia v9 vault behind a committee gate (24 h check), proofs checked by RISC Zero 3.2.0, 1 h release delay, no deposit desk and no payout service yet (`bridge.settle: false`). |
| `bridge-test-network-v5` | `"proof"` | `https://lez.nameswallet.app/` (`relay: "rpc"`) | Closed. Sepolia v5 vault, Groth16 verifier, 0 s release delay, 30 bps deposit desk. |
| `bridge-test-network-v4` | `"proof"` | `https://lez.nameswallet.app/` (`relay: "rpc"`) | Earlier proof-checked vault with 1 h minimum release delay. |
| `bridge-test-network-v3` | `"never"` | `https://lez.nameswallet.app/` (`relay: "rpc"`) | Demo vault whose outbound state started at zero; cannot release. |
| `bridge-test-network` | `"never"` | `https://lez.nameswallet.app/` (`relay: "rpc"`) | Earlier v2 demo vault on the bridge test network; cannot release. |
| `sepolia-demo-v2` | `"never"` | `http://127.0.0.1:3250` (`relay: ""`) | Local sequencer demo with RFP-021 `attest_program` configured; used by CLI-mode tests. |

When loading `config.json`, a saved built-in deployment is refreshed from the current build's `deployments.json` by name (`config.rs`, `Config::from_json`), while a custom deployment is kept as saved.

Apps can also manage bridges dynamically via `logosbr1…` bridge codes (`bridges.rs`, tested in `tests_bridges.rs::a_new_bridge_is_checked_on_both_chains_added_and_chosen_for_new_receives_only`):

| Call | Arguments | Purpose |
| :--- | :--- | :--- |
| `bridges()` | none | Lists built-in (with code) and added bridges, `active`, `active_row`, and four-word fingerprints. No chain read. |
| `bridge_code(id)` | bridge id or `""` (active) | Returns the `logosbr1…` code and four words for a listed bridge. |
| `bridge_check(code)` | `logosbr1…` string | Verifies the code on Sepolia (via this module's own RPCs) and on the code's LEZ endpoint. Stores nothing. |
| `bridge_add(code, options_json)` | code, `{"use": true}` or `"{}"` | Re-verifies on both chains and saves to `bridges.json` (mode `0600`); optionally selects it for new items. |
| `bridge_use(id)` | built-in or added id | Selects the bridge for **new** receives and send-backs. Existing stored items keep their own deployment. |
| `bridge_remove(id)` | added id | Forgets an added bridge if it is not active and no stored deposit, send-back, or claim job references it. |

Every stored deposit, send-back, and relayed claim job records the deployment it was created on. Switching bridges never re-points work in flight.

### The two wallet modes

| Mode | Default | Keys & secrets | Proving | Who sends LEZ transactions |
| :--- | :--- | :--- | :--- | :--- |
| `"names"` | Yes | Held in the `names` core module (Names Wallet). Deposit/exit secrets derived via `app_secret` (`RFP022/deposit` tag `RFP022/ck`, `RFP022/exit` tag `RFP022/ek`). `positions.json` stores only `key_index`. | Never proved by `lez_bridge`. The Names Wallet proves private calls after user approval. | Names Wallet (private calls) or bridge relay (public relayed calls). |
| `"cli"` | No | Developer setup via `set_cli()` + `set_sequencer()`. Secrets drawn randomly (`getrandom`) and saved in `positions.json` (mode `0600`). | Off by default (`proving.enabled: false`). All CLI sends run as forced `--dry-run` in this build. | `lez-bridge` CLI subprocess (`jobs.rs`), loopback sequencer only. |

In `"names"` mode, calls that need wallet approval follow a strict gate order (`names_mode.rs`, `wallet_gate`):

1. **Access** (`wallet_connect()` / `request_access`): user grants account(s).
2. **Token source** (`wallet_status()` proposes `propose_token_source` once on first connected call): required before claims or burns so the wallet can display and validate wrapped token changes.
3. **Secret scope** (`RFP022/deposit` or `RFP022/exit`): user approves `app_secret` once per `(account, scope)`.
4. **Program declaration** (for relayed public claims and burns): `declare_programs` for `[bridge_program, token_program]`.

When a gate is waiting on the user, the module returns `{ "needs": "<gate>", "request": { "request": "<id>", ... }, "message": "..." }`. Poll the request id with `wallet_request(request_id)` on a timer (2.5 s in `Main.qml`; respects an active 30 s unreachable cooldown) or `wallet_request_now(request_id)` on a manual "Check now" button (clears the cooldown first).

| Wallet call | Arguments | Purpose |
| :--- | :--- | :--- |
| `wallet_status()` | none | Returns `{mode, connected, accounts, token_source, needs}` in Names mode, or `{mode: "cli", wallet_dir, needs: null}` in CLI mode. |
| `wallet_connect()` | none | Clears unreachable cooldown and requests Names Wallet access (`request_access`). |
| `wallet_request(request_id)` | request id | Polls `request_status` once; respects unreachable cooldown; hides raw wallet check internals. |
| `wallet_request_now(request_id)` | request id | Clears unreachable cooldown and polls `request_status` once. |

### RPC lists, failover, and `eth_rpc_module`

- **Default Sepolia RPC (`eth_source: "rpc"`):** `https://sepolia.gateway.tenderly.co` (`config.rs`, `DEFAULT_SEPOLIA_RPC`).
- **Ordered Sepolia fallback list (`SEPOLIA_FALLBACK_RPCS`):**
  1. `https://sepolia.gateway.tenderly.co` (full log history, may return HTTP 429 on bursts)
  2. `https://ethereum-sepolia-rpc.publicnode.com` (blocks and `eth_call`; historical `eth_getLogs` pruned)
  3. `https://sepolia.rpc.thirdweb.com` (logs in 1,000-block spans; historical state)
- **No silent fallback for custom RPCs:** fallbacks are attached **only** when `chain_id == 11155111` and the configured URL equals `DEFAULT_SEPOLIA_RPC` (`lib.rs`, `sepolia_fallbacks`; tested in `tests_r9.rs`). A user-configured custom URL is called directly.
- **Adaptive `eth_getLogs` spans and budget:** log scans start at `DEFAULT_LOG_SPAN` (45,000 blocks), shrink automatically per `(chain_id, provider)` when an RPC reports a block-range limit, and grow back toward the provider's cap after 4 clean reads (`eth.rs`, `ChainSpanHints`). Each module call budgets 8 seconds (`DEFAULT_LOG_BUDGET`) before returning `{ "reading": { "scanned", "total", "last_block", "target_block", "message" } }` so callers can re-call and continue without hitting Basecamp's IPC timeout.
- **Proof RPC (`eth_getProof`):** defaults to `https://sepolia.rpc.thirdweb.com` (`DEFAULT_SEPOLIA_PROOF_RPC`). `set_eth_proof_rpc()` rejects `publicnode.com` on Sepolia because pruned nodes cannot serve historical storage proofs. `proof_eth_for` never falls back to pruned endpoints.
- **Optional `eth_rpc_module` (`eth_source: "logos_module"`):** routes all Ethereum reads — including `eth_getProof`, with no silent fallback — through Basecamp's `eth_rpc_module`. Call `eth_module_status()` to check readiness.

Example `eth_module_status()` answer (`modules/fixtures/v2-demo/eth_module_status.json`, shape tested in `eth.rs` and `tests_r9.rs`):

```json
{
  "success": true,
  "value": {
    "chain_id": 11155111,
    "loaded": true,
    "chain_configured": true,
    "verified_proxy": false,
    "verified_proxy_mode": "off",
    "verified_proxy_usable": false,
    "head_block": 12399405,
    "status": "ready",
    "summary": "Loaded · chain 11155111 configured · verified proxy off · head block 12,399,405",
    "detail": null,
    "error": null
  },
  "error": null
}
```

### Where files are kept

The data folder `<data>` is `LEZ_BRIDGE_MODULE_HOME` if set and non-empty, otherwise `~/.config/logos-lez-bridge` (`config.rs`, `data_dir`). Private folders are created mode `0700` and files mode `0600` (`util.rs`).

| Path under `<data>` | Contents | Contains secrets? |
| :--- | :--- | :--- |
| `config.json` | RPCs, `eth_source`, `deployment`, `wallet` mode, `cli`, `wallet_dir`, `proving`, `release_prover`, `settle_rpc`. | No. |
| `positions.json` | `deposits`, `redeems`, `send_backs`, `claim_delays`, `removed_deposits`, `removed_send_backs`. | **CLI mode** (random deposit/exit secrets), and any deposit added with `import_deposit()` (which stores `secret` in **any** mode, including Names mode). Names-derived `make_deposit_request()` / `recover()` / `send_back_plan()` entries never store secrets. |
| `wallet.json` | Names mode `jobs`, `relayed_jobs`, `exit_next`, `token_source_request`, `relay_declared`, `relay_uncertain`, `private_uncertain`. | No (public facts only). |
| `bridges.json` | Added `logosbr1…` bridge codes (`added`, max 8) and remembered send-back addresses (`recipients`, max 20). | No. |
| `holdings.json` | Cached CLI balance read (`as_of`, `value` or `error`). | No. |
| `fixtures.json` | Persisted fixture folder path set by `set_fixtures()`. | No. |
| `jobs/<id>.json`, `jobs/<id>.log` | CLI background job records and filtered output logs (pruned 14 days after completion). | No (`--secret-file -` goes over stdin; nullifiers stripped from `log_tail`). |
| `material/leaves-<root>.txt`, `material/<anchor>-<root>/{header.rlp.hex,eth_getProof.json}` | Verified Merkle leaves, block header RLP, and storage proof cache. | No (public chain data). |
| `vault-logs/<chain_id>-<vault>.json` | Cached finalized Ethereum `Deposit` events (cleared when RPC or `eth_source` changes). | No (public chain data). |
| `lez-blocks/<deployment>-<pda>.json` | Cached LEZ blocks mentioning a deployment's config PDA. | No (public chain data). |
| `send-back/<id>/` | The leaves the prover reads (`leaves.txt`), its `receipt.bin` (at `send-back/<id>/receipt.bin` or `send-back/<id>/run/prove/receipt.bin`) and `journal.hex`. | No. A secret file `k` an older build left here is deleted. |
| `reader-wallet/` | Empty CLI reader wallet created automatically if Names mode falls back to a local CLI. | Empty wallet (no funds). |
| `tmp/` | Short-lived mode `0600` files for CLI `--secret-file` / `--emit-call`, deleted immediately after execution. | Transient only. |

---

## 2. Inbound flow, deposit to claim

Sources: `modules/lez_bridge/rust-lib/src/lib.rs`, `modules/lez_bridge/rust-lib/src/plan.rs`, `modules/lez_bridge/rust-lib/src/delay.rs`, `modules/lez_bridge/rust-lib/src/names_mode.rs`, `modules/lez_bridge/rust-lib/src/receive.rs`, `modules/lez_bridge/rust-lib/src/relayed.rs`, `modules/lez_bridge/rust-lib/src/jobs.rs`.

### Call order

| Step | Calls | Purpose |
| :--- | :--- | :--- |
| 1. Plan | `registry()`, `plan_deposit(token, amount)` | Read denominations/caps and split a human amount into standard denominations with a staggered schedule. |
| 2. Deposit request | `make_deposit_request(token, denom_index, account)` or `make_public_deposit_request(token, denom_index, account, confirm_weaker)` (also `import_deposit(deposit_json)`, `receive_request(id)`) | Derive commitment, save deposit locally, return deposit code (`logosreq1…`), QR matrix, compare words, and Ethereum tx steps. |
| 3. Watch deposit | `deposits()` (private/CLI or all deposits) or `receives()` + `receive_status(id)` (Names "Receive from Ethereum" 60 s poll) | Track inclusion on Ethereum, finality, LEZ anchor/root recording, anonymity set, and random privacy delay. |
| 4. Privacy delay | Automatic in `deposits()`, `receive_status()`, `claim_plan()`, `relayed_claim_check()` | Uniform random delay `[1 h, 48 h]` drawn once per deposit when first seen anchored/claimable; override requires `claim_early: true` and `confirm_weaker: true`. |
| 5a. Claim (CLI or Names private) | `claim_plan(id)` → `claim(id, options_json)` → `job(id)` / `jobs()` (`pause_job(id)`, `resume_job(id)`, `cancel_job(id)`) | Dry-run / build claim call, start proving job (CLI or Names Wallet), poll phases to `done`. |
| 5b. Claim (relayed public) | `relayed_claim_check(claim)` / `relayed_claim_check_with(claim, options_json)` / `relayed_claim_check_deposit(id, options_json)` → `relayed_claim(check_id, options_json)` (or `relayed_claim_build(check_id)` + `relayed_claim_submit(check_id, transaction)`) → `relayed_claim_status(job_id)` / `relayed_claims()` (`relayed_claim_cancel(job_id)`, `relayed_claim_forget(check_id)`) | Dry-run public claim, sign in Names Wallet (or host), hand half-signed tx to bridge relay, poll to confirmation. |

### Step 1: Plan a deposit (`plan_deposit`)

Request (from `tests.rs::a_deposit_plan_uses_the_vaults_denominations` and `modules/fixtures/v2-demo/plan_deposit.json`):

```json
{
  "method": "plan_deposit",
  "args": ["dUSDC", "1,250"]
}
```

Answer (excerpted from `modules/fixtures/v2-demo/plan_deposit.json`, verified by `tests.rs::a_deposit_plan_uses_the_vaults_denominations` and `tests_u5.rs::u5_plan_deposit_uses_random_delay_and_keeps_small_set`):

```json
{
  "success": true,
  "value": {
    "symbol": "dUSDC",
    "decimals": 6,
    "amount": "1250000000",
    "bridged": "1200000000",
    "bridged_text": "1,200",
    "remainder": "50000000",
    "remainder_text": "50",
    "deposit_fees": "0",
    "deposit_fees_text": "0",
    "total_to_send": "1200000000",
    "total_to_send_text": "1,200",
    "spread_s": 54924,
    "spread_text": "3 deposits over about 15 h",
    "claim_advice": "Each piece waits a random time between 1 h and 48 h once claimable. Waiting a random time makes it harder to guess which deposit is yours among others of the same amount.",
    "summary": [
      { "count": 1, "denom_index": 1, "denom_text": "1,000" },
      { "count": 2, "denom_index": 0, "denom_text": "100" }
    ],
    "pieces": [
      {
        "denom_index": 1,
        "denom": "1000000000",
        "denom_text": "1,000",
        "deposit_fee": "0",
        "anonymity_set": 1,
        "send_after_s": 0,
        "send_after_text": "now",
        "claim_delay_text": "60 min–24 h"
      }
    ],
    "warnings": [
      "Only 1 deposit of 1,000 dUSDC so far. A claim of this amount is easy to match while few others exist: wait for more before claiming.",
      "50 dUSDC does not fit a denomination and stays with you. Sending an odd amount some other way would make you easy to recognise."
    ],
    "privacy": {
      "flow": "deposit",
      "level": "private",
      "requires_confirmation": false
    }
  },
  "error": null
}
```

### Step 2: Create a deposit request (`make_deposit_request`, `make_public_deposit_request`)

- `make_deposit_request(token, denom_index, account)` refuses public accounts.
- `make_public_deposit_request(token, denom_index, account, confirm_weaker)` allows a public account only when `confirm_weaker == "true"`, because a public claim publishes the secret on LEZ and permanently links the Ethereum deposit to that LEZ account.
- In Names Wallet mode, the first call may return `{ "needs": "connect" | "public_account" | "secret", "request": ..., "message": ... }` if the wallet gate is not yet approved. Once approved, the module scans `app_secret` batches of 64 against the vault's `Deposit` logs to pick the next unused `key_index`, stores the deposit **without** its secret, and returns `derivation` plus `request`, `request_url`, `request_qr`, `compare` (4 compare words + first/last 6 hex digits), `steps`, and `bridge_fee` (when the deployment uses a deposit desk; desk deployments set `eip681: null` and `qr: null` so wallets do not bypass the desk fee).
- To display the same deposit code and QR again in a later session without calling the wallet or reading any chain, call `receive_request(id)`.
- To import a standalone deposit secret, call `import_deposit(deposit_json)` with `{"secret": "0x...", "account": "<id>", "token": "dUSDC", "denom_index": 0}` (needs the `lez-bridge` CLI to recompute the commitment, and stores `secret` in `positions.json` in any wallet mode).

Request (from `tests.rs::a_deposit_request_keeps_its_secret_here`):

```json
{
  "method": "make_deposit_request",
  "args": ["dUSDC", "0", "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC"]
}
```

Answer (key fields from `tests.rs::a_deposit_request_keeps_its_secret_here`, which uses `C_V100B` / `dep-188c6f3a5a40`; see also `modules/fixtures/v2-demo/make_deposit_request.json` for a full recorded reply; `request`, `request_url`, `request_qr`, `eip681`, `qr`, and `export_text` omitted for brevity):

```json
{
  "success": true,
  "value": {
    "deposit": {
      "id": "dep-188c6f3a5a40",
      "symbol": "dUSDC",
      "eth_token": "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
      "denom_index": 0,
      "denom": "100000000",
      "account": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
      "account_kind": "private",
      "commitment": "0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd",
      "claimed": false,
      "source": "module"
    },
    "symbol": "dUSDC",
    "denom_text": "100",
    "deposit_fee_text": "0",
    "total": "100000000",
    "total_text": "100",
    "bridge_fee": null,
    "vault": "0x8C8b2664De28e5287158db4DB65D448638871b74",
    "chain_id": 11155111,
    "commitment": "0x188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd",
    "account_kind": "private",
    "compare": {
      "first": "188c6f",
      "last": "00bacd",
      "words": ["erode", "spare", "helmet", "welcome"],
      "words_text": "erode · spare · helmet · welcome"
    },
    "steps": [
      {
        "step": "approve",
        "to": "0xAc207b9Bfebf3eF7C26297eA6AbaDeEcCC4Aa71e",
        "value": "0",
        "data": "0x095ea7b30000000000000000000000008c8b2664de28e5287158db4db65d448638871b740000000000000000000000000000000000000000000000000000000005f5e100",
        "text": "Approve the vault to take 100 dUSDC"
      },
      {
        "step": "deposit",
        "to": "0x8C8b2664De28e5287158db4DB65D448638871b74",
        "value": "0",
        "data": "0x07e8d10c000000000000000000000000ac207b9bfebf3ef7c26297ea6abadeeccc4aa71e0000000000000000000000000000000000000000000000000000000000000000188c6f3a5a409e9ac4a5c69fb55213593b4b1774eadca84ede91ec44e300bacd",
        "text": "Deposit 100 dUSDC through the vault"
      }
    ],
    "send_in_basecamp": {
      "available": false,
      "reason": "Sending from Basecamp comes with the Logos Ethereum module. Until then, open the deposit code on the deposit page, or send these steps from any Ethereum wallet."
    },
    "privacy": {
      "flow": "deposit",
      "level": "private"
    }
  },
  "error": null
}
```

Note: `make_deposit_request()` never sends an Ethereum transaction itself (`send_in_basecamp.available` is `false`). The user sends the deposit via the bridge deposit page (`request_url` / `request_qr`) or any Ethereum wallet using `steps`.

### Step 3: Watching a deposit land (`deposits`, `receives`, `receive_status`)

- **`deposits()`** reads every stored deposit on its own deployment's vault (`deposit_deployment`), returning each deposit's `stage`, `stage_text`, `anonymity_set`, `recent_others`, `guess` (`{others, window_h, now_pct, wait_pct, assumes}`, or `null` when `recent_others` is unknown / reading / unread), `deposits_after`, `claim_after`, `claim_delay`, and 5-step `timeline` (`sent`, `finalized`, `anchored`, `suggested`, `claimed`).
  - Stages: `requested` → `included` → `finalized` → `waiting` (under anchor, inside random privacy delay) → `claimable` → `claimed` (or `unknown` while `reading` or during a transient outage).
  - If the 8 s scan budget runs out, `deposits()` returns top-level `reading: { scanned, total, message }`; poll again until `reading` is absent.
- **`receives()`** lists this install's Names Wallet receives (`derivation == "names-app"`), newest first, with the last saved stage — **no chain or wallet read**.
- **`receive_status(id)`** is designed for a 60 s poll: it reads `latest`, `finalized`, and `depositCount` on Sepolia (re-reading `Deposit` logs only when `depositCount` changes), then checks the deposit's nullifier PDA and either the RFP-021 light client (if `attest_program` is set) or the newest 8 recorded root PDAs on LEZ. No wallet call is made.
  - Stages: `requested` → `deposited` (includes `confirmations` and `final_in_min`) → `final` → `waiting` (during privacy delay) → `claimable` → `claimed` (plus `reading` or `unknown`).
  - Native RFP-021 light-client reads (`lez.rs::read_light_client_counted_detailed`) are pinned in `tests_v8.rs` against recorded LEZ v0.4.1 public testnet `getAccount` answers in `testdata/lez041-lc-store-20261224.json` (291-byte store PDA), `testdata/lez041-lc-anchor-20261224.json` (114-byte anchor PDA), and `testdata/lez041-missing-account-20261224.json` (`result: null`), pinning PDA derivation, borsh decoding, Sepolia `block_by_hash` anchor-block resolution, and fail-closed refusals.

Example `deposits()` entry (from `tests.rs::a_claim_is_planned_by_a_dry_run_and_runs_as_a_forced_dry_run` and `modules/fixtures/v2-demo/deposits.json`):

```json
{
  "success": true,
  "value": {
    "as_of": 1794576622780,
    "finalized_block": 12126196,
    "anchor_block": 12123027,
    "has_attestation": true,
    "deposits": [
      {
        "id": "dep-188c6f3a5a40",
        "symbol": "dUSDC",
        "denom": "100000000",
        "denom_text": "100",
        "account": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "account_kind": "private",
        "leaf_index": 1,
        "block": 12122994,
        "anonymity_set": 3,
        "deposits_after": 1,
        "claim_after": 1794623304,
        "claimed": false,
        "stage": "waiting",
        "stage_text": "Waiting random privacy delay. Waiting a random time makes it harder to guess which deposit is yours among others of the same amount."
      }
    ]
  },
  "error": null
}
```

### Step 4: Random privacy delay and `claim_early`

Source: `modules/lez_bridge/rust-lib/src/delay.rs` (tested in `delay.rs::tests` and `tests_u5.rs`).

- When a deposit is first observed anchored / claimable, the module draws one uniform random offset in **`[3600, 172800]` seconds (1 h to 48 h)** from the OS CSPRNG (`getrandom` with rejection sampling) and persists `claim_after = now_s + delay_s` in `positions.json`.
- The draw is **never re-drawn** across restarts and **never sent** to any server, relay, wallet proposal, or log. Replies expose `claim_after` and `claim_delay: { waiting, ready_at, remaining_s, why, override_recorded }` — never the raw `claim_delay_s` offset.
- Before `claim_after`, `claim()`, `relayed_claim()`, `relayed_claim_build()`, and `relayed_claim_submit()` refuse with `"Nothing was sent"` unless the user explicitly overrides with:

```json
{
  "claim_early": true,
  "confirm_weaker": true
}
```

- Passing `claim_early: true` without `confirm_weaker: true` is refused by `privacy::require_confirmation`.
- For host-signed flows whose `relayed_claim_build(check_id)` / `relayed_claim_submit(check_id, tx)` take no options JSON, pass `{"claim_early": true, "confirm_weaker": true}` to `relayed_claim_check_with()` or `relayed_claim_check_deposit()` first; that records `claim_early: true` on the deposit in `positions.json`.
- Overrides are recorded **per deposit** and never affect other deposits.

### Step 5a: Private claim — CLI wallet mode and Names Wallet mode

#### Dry-run / plan (`claim_plan`)

Request (from `tests.rs::a_claim_is_planned_by_a_dry_run_and_runs_as_a_forced_dry_run`):

```json
{
  "method": "claim_plan",
  "args": ["dep-188c6f3a5a40"]
}
```

In **CLI mode**, `claim_plan()` prepares leaves/header/storage proof (`material/`) and runs `lez-bridge --dry-run claim-attested`. In **Names Wallet mode**, `claim_plan()` checks gates, fetches `k` via `app_secret`, and builds the attested `propose_private_call` JSON natively when `cli` is unset (`names_mode.rs`, `names_claim_call_native`, verified by `tests_v8.rs`) or via CLI `--emit-call` when `cli` is set (`tests_names.rs`).

Answer in Names mode (from `modules/fixtures/v2-demo/claim_plan__names.json`, tested in `tests_names.rs` and `tests_v8.rs`):

```json
{
  "success": true,
  "value": {
    "ok": true,
    "wallet": "names",
    "error": null,
    "recipient": "B8UnZGJdFP3dtvUFeXsp8NTySWBY2qU8FwDK4oari3wT",
    "recipient_kind": "one_time",
    "sponsored": true,
    "sponsor": "20000000",
    "root": "0xbe1e080d85207b6b7832392daf38ce65347cabe7902bed16e3251ee03a21d3e8",
    "claim_early": true,
    "claim_after": 1794623304,
    "claim_delay": {
      "waiting": true,
      "ready_at": 1794623304,
      "remaining_s": 46691,
      "why": "Waiting a random time makes it harder to guess which deposit is yours among others of the same amount.",
      "override_recorded": false
    },
    "call": {
      "programs": [
        "JECKBkvoc2e3dC18Wm6zZJEC2BGMwUwLsdZiQzYTnUx7",
        "4VScJ7mtwaanQ5gcSZZw2iAMHYAbLrVmbYKwEGx2eSex",
        "4VhxvwLN5n3u3rZbsz2VNFVavLwc1niNvgxq8JJ15veK"
      ],
      "accounts": 7,
      "message_bytes": 6595,
      "fee_payer": "account",
      "declared": {
        "max_fee": "20000000",
        "credits": [
          {
            "asset": "FBqNAwJs9T4eNDw9pQXxXrLZNcnR1sTnnBEYzhudLQZJ",
            "amount": "100000000"
          }
        ]
      }
    },
    "proving": {
      "estimate_s": 671,
      "estimate_text": "about 11 minutes",
      "peak_mb": 9403,
      "min_ram_gb": 16,
      "enabled": false
    },
    "sends_enabled": true,
    "approval": "Your Names app shows what this claim does, simulated by your wallet, and asks you to approve. Your wallet proves it on this computer after you approve; this app never proves."
  },
  "error": null
}
```

#### Starting and following the claim job (`claim`, `job`, `jobs`, `pause_job`, `resume_job`, `cancel_job`)

Request (from `tests.rs::a_claim_is_planned_by_a_dry_run_and_runs_as_a_forced_dry_run`):

```json
{
  "method": "claim",
  "args": [
    "dep-188c6f3a5a40",
    "{\"reveal_recipient\":false,\"claim_early\":true,\"confirm_weaker\":true}"
  ]
}
```

Options accepted by `claim(id, options_json)`: `reveal_recipient` (bool; mints to private account by name instead of one-time address, disables fee sponsoring, needs `confirm_weaker: true`), `claim_early` (bool; needs `confirm_weaker: true`), `confirm_weaker` (bool), `dry_run` (bool; CLI mode only — forced to `dry_run: true` while `proving.enabled == false`, and when `proving.enabled == true`, `dry_run: false` is refused with `"real sends need the CLI to read secrets from a file (CLI-CONTRACT.md §0.4) and run under the memory guard; this build does not start them"`), `after_uncertain` (bool; Names mode only, after checking the Names app following a timeout), `relay` (bool; Names mode only: the bridge's relay pays the fee, see "The relay pays a private claim" below).

Answer in Names Wallet mode while proving (`job("wr-1794576623852")`, from `modules/fixtures/v2-demo/job__wallet.json`, tested in `tests_names.rs`):

```json
{
  "success": true,
  "value": {
    "id": "wr-1794576623852",
    "kind": "claim",
    "subject": "dep-188c6f3a5a40",
    "wallet": "names",
    "request": "41d2c8e0f1a2b3c4d5e6f708192a3b4c",
    "state": "running",
    "phase": "prove",
    "phases": [
      { "phase": "approve" },
      { "phase": "simulate" },
      { "phase": "prove" }
    ],
    "elapsed_s": 362,
    "phase_elapsed_s": 290,
    "prove_estimate_s": 671,
    "peak_estimate_mb": 9403,
    "peak_rss_mb": 0,
    "dry_run": false,
    "can_pause": false,
    "can_resume": false,
    "can_cancel": true,
    "note": "Your wallet is proving it on this computer (about 11 minutes, about 9.5 GB of memory).",
    "wallet_request": {
      "state": "running",
      "check": "ready",
      "phase": "prove"
    },
    "result": null,
    "error": null
  },
  "error": null
}
```

#### Job phases and controls

| Job kind | ID prefix | Ordered `phases` | Terminal `state` values | Controls |
| :--- | :--- | :--- | :--- | :--- |
| CLI job (`jobs.rs`) | `claim-`, `redeem-`, `admin-`, `release-proof-` | `fetch` → `simulate` → `prove` → `submit` → `confirm` → `done` | `done`, `failed`, `cancelled`, `unknown` | `pause_job()` / `resume_job()` (`SIGSTOP`/`SIGCONT`, refused when `guarded: true`), `cancel_job()` (`SIGTERM`, then `SIGKILL` after 5 s). Only one CLI wallet job runs at a time. |
| Names Wallet job (`wallet.rs`) | `wr-` | `approve` → `simulate` → `prove` → `submit` → `confirm` → `done` | `done`, `failed`, `cancelled` | `pause_job()` / `resume_job()` always refused (controlled by Names app); `cancel_job()` calls `cancel_request` while `phase` is before `submit`. |
| Relayed claim job (`relayed.rs`) | `rc-job-` | `approve` → `relay` → `confirm` → `done` | `done`, `failed`, `cancelled` | `relayed_claim_cancel()` while waiting in `approve`; `relayed_claim_forget()` drops checked key from memory. |

A finished Names Wallet job's `result` is `{tx, block, ok}`: the wallet names the transaction only, so the module asks the LEZ endpoint for its block (`getTransaction`) when the job ends, again at most every 10 s while LEZ doesn't answer (`block` is null until then), and keeps it. A burn's `update_status` in `exits()` goes by this block.

Poll `jobs()` for all CLI + Names jobs newest first, and `job(id)` for one job.

#### The relay pays a private claim (`{"relay": true}`)

For a person whose Names Wallet holds no LEZ (`relay_private.rs`, tested in `tests_relay_private.rs`). `claim_plan(id)` adds `relay_pays` when the bridge's float does not sponsor the claim and the bridge's relay answers `bridge_relayInfo [bridge]` with `private_claims: true`:

| Field | Meaning |
|---|---|
| `available` | `claim(id, {"relay": true})` works now. |
| `wallet_can` | The Names Wallet answers `propose_private_relayed_call`. **No released wallet does yet** (the request: `modules/NAMES-RELAY-CLAIM.md`). |
| `closed` / `why_not` | Why the relay takes no claims now, in its words / the sentence to show. |
| `kept_proof` | A proof made earlier is on this computer: claiming again needs no approval and no proving. |
| `text`, `leaks` | What to say before the person chooses: who pays, and what the relay and everybody learn. |

The job is a `wr-` job like any private claim, with `relayed: true` while it is handed over. The wallet proves and sends nothing; this module gives the proof to the relay (`bridge_relayPrivateClaim [hex, false, bridge]`), keeps it in `<data>/relay-claims/` and sends the same bytes again when the relay is busy or silent (40 tries at most), looking at the claim nullifier first. A refusal ends the job with `error.code: "relay_refused"` (`"relay_unanswered"` when an earlier try got no answer and may have been sent) and keeps the proof; a kept proof that is refused again is thrown away. **The app has to run until the relay has taken the claim**: an ordinary claim is sent by the wallet itself.

### Step 5b: Public relayed claim (`relayed_claim_*`)

For public accounts (`Public/<id>`) on deployments with `relay: "rpc"`. The wallet signs the claim and the bridge's relay submits it and pays the LEZ fee (so the public account needs 0 LEZ).

1. **Check (dry run, nothing proposed or sent):**
   - From a claim file (JSON string, absolute path, or `file://…`): `relayed_claim_check(claim)` or `relayed_claim_check_with(claim, "{\"wallet_hint\":false}")` (pass `wallet_hint: false` when the caller **is** the Names app so `lez_bridge` does not call back into `names`).
   - From a stored Names Wallet public deposit: `relayed_claim_check_deposit(id, options_json)` (re-derives `k` via `app_secret` without a claim file).
   - Keeps the claim key **in memory only** under the returned `id` (`rc-…`); wiped on drop or `relayed_claim_forget(check_id)`.

Request (from `tests_relayed.rs::the_dry_run_checks_everything_and_builds_the_call_without_sending`):

```json
{
  "method": "relayed_claim_check",
  "args": ["{\"format\":\"logos-bridge-claim\",\"version\":1,\"chainId\":\"11155111\",\"vault\":\"0x8c8b2664de28e5287158db4db65d448638871b74\",\"cfgId\":\"0x7f1ab05e910781ef1c6bd7747b8221372377dc785bc09e303e687d2d4f284b11\",\"token\":{\"address\":\"0x0000000000000000000000000000000000000000\",\"symbol\":\"ETH\",\"decimals\":18},\"denominationIndex\":0,\"amount\":\"10000000000000000\",\"logosAccount\":\"Public/7kHXTZHzMCz3PgiQVA9PE5DZLa18xpYvijdPCPK4J6ak\",\"claimKey\":\"0x...\",\"commitment\":\"0x...\"}"]
}
```

Answer (from `modules/fixtures/v2-demo/relayed_claim_check.json`, verified by `tests_relayed.rs::the_dry_run_checks_everything_and_builds_the_call_without_sending`):

```json
{
  "success": true,
  "value": {
    "ok": true,
    "id": "rc-5c1e0f2d9a7b4e13",
    "error": null,
    "network": "LEZ 0.4 · bridge test network",
    "wording": "The wallet signs the claim; the bridge's relay sends it and pays the fee.",
    "privacy": "A public claim publishes the claim secret and links the Sepolia deposit to this account.",
    "claim_after": 1791454800,
    "claim_early": true,
    "claim_delay": {
      "waiting": true,
      "ready_at": 1791454800,
      "remaining_s": 21600,
      "why": "Waiting a random time makes it harder to guess which deposit is yours among others of the same amount.",
      "override_recorded": false
    },
    "deposit": {
      "amount_text": "0.01 ETH",
      "symbol": "ETH",
      "amount": "10000000000000000",
      "decimals": 18,
      "account": "Public/7kHXTZHzMCz3PgiQVA9PE5DZLa18xpYvijdPCPK4J6ak",
      "leaf_index": 7,
      "leaves": 9,
      "block": 12131204,
      "finalized_block": 12131290
    },
    "root": "0xd5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5",
    "relay": {
      "payer": "Public/1HHhGGKfxtpAL5Uno5QqowGy748EUkYS6QGLFgQMgNT",
      "max_gas": 250000,
      "max_fee": "2500000",
      "reserve_at_head": "2003040"
    },
    "checks": [
      { "key": "file", "ok": true, "text": "Claim file checked: its commitment follows from its claim key, account, token and amount." },
      { "key": "bridge", "ok": true, "text": "Bridge read on LEZ 0.4 · bridge test network: ETH claims are open." },
      { "key": "deposit", "ok": true, "text": "Deposit found on Sepolia: leaf 7 of 9, final." },
      { "key": "root", "ok": true, "text": "Vault root recorded on LEZ 0.4 · bridge test network (the root after leaf 8)." },
      { "key": "unclaimed", "ok": true, "text": "Not claimed yet." },
      { "key": "relay", "ok": true, "text": "The bridge's relay pays the fee (at most 2,500,000)." }
    ],
    "wallet": {
      "available": true,
      "connected": true,
      "given": true,
      "network": "lez-0.4",
      "needs": null
    },
    "dry_run": true
  },
  "error": null
}
```

2. **Propose or sign:**
   - **Standard host (external app):** call `relayed_claim(check_id, options_json)`. Returns `{ "needs": "connect" | "public_account" | "programs" | "uncertain", ... }` while a gate is open, or a running `rc-job-…` job at phase `approve`.
   - **Wallet host (e.g. the Names app itself):** call `relayed_claim_build(check_id)` to get the exact `propose_relayed_call` payload (`account`, `call`, `summary`, `watch`), sign it locally, and pass the half-signed hex transaction to `relayed_claim_submit(check_id, transaction)` (starts the job at phase `relay`).
3. **Advance and watch (`relayed_claim_status`, `relayed_claims`):**
   - Poll `relayed_claim_status(job_id)` — each call advances the state machine (`approve` → `relay` → `confirm` → `done`). If the relay payer's nonce moved because another claim went first, the module waits for the nonce to settle and either re-signs silently (`resign_relayed_call`, up to 3 times within 10 minutes) or sets `needs: "sign_again"` for a wallet host.

Answer when finished (`relayed_claim_status("rc-job-1794640000000-3a9f1c")`, from `modules/fixtures/v2-demo/relayed_claim_status__done.json`, verified in `tests_relayed.rs`):

```json
{
  "success": true,
  "value": {
    "id": "rc-job-1794640000000-3a9f1c",
    "kind": "relayed_claim",
    "check": "rc-5c1e0f2d9a4b7c31",
    "host": "bridge_app",
    "account": "Public/7kHXTZHzMCz3PgiQVA9PE5DZLa18xpYvijdPCPK4J6ak",
    "network": "LEZ 0.4 · bridge test network",
    "amount_text": "0.01 ETH",
    "symbol": "ETH",
    "state": "done",
    "phase": "done",
    "phases": [
      { "phase": "approve", "reached": true },
      { "phase": "relay", "reached": true },
      { "phase": "confirm", "reached": true },
      { "phase": "done", "reached": true }
    ],
    "tx": "6ebbbbc7000000000000000000000000000000000000000000000000e64d4e11",
    "block": 1204,
    "result": {
      "tx": "6ebbbbc7000000000000000000000000000000000000000000000000e64d4e11",
      "block": 1204,
      "ok": true,
      "balance": "10000000000000000",
      "balance_text": "0.01 ETH",
      "native": "0",
      "wallet_note": "Your Names Wallet's LEZ 0.4 view (the bridge test network) shows this balance."
    },
    "can_cancel": false,
    "error": null,
    "note": null
  },
  "error": null
}
```

---

## 3. Outbound flow, burn to release

Sources: `modules/lez_bridge/rust-lib/src/sendback.rs`, `modules/lez_bridge/rust-lib/src/withdraw.rs`, `modules/lez_bridge/rust-lib/src/lib.rs`, `modules/lez_bridge/rust-lib/src/names_mode.rs`, `modules/lez_bridge/rust-lib/src/lez_blocks.rs`, `modules/lez_bridge/rust-lib/src/delay.rs`.

The module supports two outbound interfaces:

1. **Send-back (`send_back_*`)** — the end-to-end public-account withdrawal flow on `release == "proof"` deployments (such as `bridge-test-network-v5` and `bridge-test-network-v4`).
2. **Redemption pieces (`plan_redeem()`, `redeem()`, `exits()`, `release()`)** — the multi-piece redemption flow for private accounts (Names mode) and developer CLI setups.

### Flow A: Send back to Ethereum (`send_back_*`)

| Step | Calls | Purpose |
| :--- | :--- | :--- |
| 1. Check availability & recipient | `send_back_link()`, `send_back_check(code)`, `send_back_recipients(account)`, `send_back_forget(account, address)` | Check if active deployment supports proof releases, validate a `logoswd1…` withdraw-to code or EIP-55 Ethereum address (plus contract & history warnings), manage remembered recipients. |
| 2. Plan & derive exit secret | `send_back_plan(token, denom_index, account, code)` | Derive exit secret `k'` via `app_secret` (`RFP022/exit`), compute exit commitment `E` and release nullifier, store `sb-…` without `k'`. |
| 3. Build & burn on LEZ | `send_back_build(id)` + `send_back_burn(id, options_json)` (or `send_back_submit(id, transaction)` for wallet hosts) | Build `BurnWithNotice` relayed call (`bridge_public_burn`), sign in Names Wallet, submit via `bridge_relayBurn`. |
| 4. Wait for LEZ & Ethereum | `send_backs()`, `send_back_status(id)` | 60 s poll: watch burn inclusion, decide the burn's result from its LEZ transaction receipt where the network gives one or otherwise from the Ethereum vault/gate check (never the account balance), wait for vault `StateUpdated` log containing `exit_leaf`, track `releasable_at` and random release delay `[1 s, 24 h]`. |
| 5. Prove, wrap, settle, release | `set_release_prover(argv_json)` + `send_back_prove(id)`, `send_back_seal(id, seal)`, `send_back_settle(id, options_json)`, `send_back_release_code(id)`, `release(exit_id, relayer_json)` | Produce or attach Groth16 seal (verified read-only against vault verifier), or hand the proof to the payout service (`bridge_settle`), and generate `logosrel1…` release code. |

#### Send-back stages (`sendback.rs`, `stage_text`)

| Stage | Meaning |
| :--- | :--- |
| `planned` | Exit commitment `E` stored; ready to approve burn. |
| `approve` | Waiting for user approval in the Names app. |
| `burning` | Handed to `bridge_relayBurn`; waiting for LEZ block inclusion (~15 s). |
| `checking` | Included in a LEZ block; checking the burn's result. When `burn_tx` is present, polls read LEZ `getTransactionReceipt` (`lez::tx_receipt_cached`): `success: true` moves to `burned`, `success: false` moves to `reverted`, and `null` or a malformed receipt sets `burn_check_vault: true` so the Ethereum vault/gate check runs in the same poll. If the LEZ endpoint does not serve `getTransactionReceipt` (JSON-RPC error `-32601` with any non-transient HTTP status, or HTTP 403/404/405 with a JSON body, e.g. LEZ v0.4.0-rc3), that refusal is not an error: the process remembers it per LEZ endpoint URL for one hour (skipping the call during that hour, and treating a backwards clock jump as expired), runs the Ethereum vault/gate check in the same poll, and sets a plain `note` explaining that this LEZ network doesn't report whether a transaction applied so the app waits for Ethereum to record the burn (adding on bridges without a committee gate, v5 and older, that a burn that didn't apply stays at this step). Transient, busy, rate-limited, and outage errors still back off and retry later (nothing remembered); other non-outage errors (such as JSON-RPC `-32602`/`-32603`, HTTP 400/401, or an HTML 403 page) are handled like `null` for that poll without being remembered. When `burn_tx` is absent (an ambiguous post found by block scan, or a record rebuilt by recovery), no receipt is read: `burn_check_vault: true` is set immediately so the Ethereum vault/gate check decides (`recorded` when the leaf appears, or `reverted` when a finalized committee-gate update passes `burn_block` without it), and a plain `note` states that the app waits for Ethereum to record the burn (adding on any bridge without a committee gate that a burn that didn't apply stays at this step). **Known limit:** on any bridge without a committee gate (v5 and older), a burn that didn't apply stays in `checking` whenever the LEZ network does not serve receipts **or** the record has no `burn_tx` (even where receipts are served). The account's token balance is never read or used to decide whether a burn applied. |
| `reverted` | **Final stage.** Burn transaction was included on LEZ but did not apply; tokens remain in the account, any ambiguous-post fields are cleared, and later `send_back_status()` polls make 0 chain reads. Because the relay permanently marks an included exit as submitted, `send_back_burn()` / `send_back_submit()` ("Try again") refuse and tell the person to start a new send-back; `send_back_plan()` for the same token and amount then creates a new exit at the next index while the reverted one stays listed. |
| `burned` | Confirmed burned on LEZ; waiting for Ethereum vault `StateUpdated` to record the exit root. |
| `recorded` | Exit leaf recorded in the Ethereum vault's exit tree; ready for release proof or settlement. |
| `proving` | Local release prover helper running (21 to 24 s, about 1.6 GB of memory). |
| `proved` | Local RISC Zero `receipt.bin` ready; waiting for Groth16 wrap / settlement. |
| `wrapped` | Groth16 `seal` verified on-chain; waiting for vault `releasable_at` plus random release delay (`[1 s, 24 h]`). |
| `releasable` | Vault delay and random release delay passed (or `claim_early` confirmed); ready for `send_back_release_code()` or `release()`. |
| `released` | `releaseNullifierSpent` is true on Ethereum (`released_tx` recorded). |

#### Real send-back requests and answers

Tested end-to-end in `tests_sendback.rs::a_send_back_goes_from_the_code_to_the_release` and `tests_sendback.rs::the_names_wallet_signs_the_burn_and_the_relay_sends_it`.

1. **Check a withdraw-to code (`send_back_check`):**

Using vector 0 from `web/deposit/test/vectors/withdraw-address-v1.json` (verified by `withdraw.rs::tests::an_address_makes_the_page_s_code_and_untyped_addresses_are_refused` and `sendback.rs::send_back_check_now`):

```json
{
  "method": "send_back_check",
  "args": ["logoswd1qyqqqqqqqz4rdfa0hhceys6wnzytkg76umedzhh2vfrw6yrgk4y59gm6uh8t5dx50mac6vazj0fewhgqd38k20"]
}
```

```json
{
  "success": true,
  "value": {
    "ok": true,
    "recipient": "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d",
    "recipient_short": "0x68B5…975d",
    "recipient_halves": ["0x68B54942A37aE5ceBA34", "D47eFB8d33a293d3975d"],
    "route": "code",
    "code": "logoswd1qyqqqqqqqz4rdfa0hhceys6wnzytkg76umedzhh2vfrw6yrgk4y59gm6uh8t5dx50mac6vazj0fewhgqd38k20",
    "address_warning": null,
    "history": null,
    "words": ["lens", "mushroom", "enjoy", "orient"],
    "words_text": "lens · mushroom · enjoy · orient",
    "fee_choice": 0,
    "chain_id": 11155111,
    "vault": "0xAFbDF192434E9888Bb23DAE6f2D15Eea6246eD10",
    "warnings": []
  },
  "error": null
}
```

When given a plain EIP-55 Ethereum address instead of a `logoswd1…` code, `route` is `"address"`, `address_warning` is `"Withdrawals to a wrong address can't be recovered."`, and `history` reports `{ "checked": true, "sent": <tx_count>, "balance": "<wei>", "balance_text": "<n> ETH" }` (a warning only, never a block).

2. **Plan a send-back (`send_back_plan`):**

```json
{
  "method": "send_back_plan",
  "args": [
    "ETH",
    "0",
    "Public/5DNyon1w3jf4Ai2ANzLz1bYnrkeFwuoNRmTL48FTGGb7",
    "logoswd1qyqqqqqqqz4rdfa0hhceys6wnzytkg76umedzhh2vfrw6yrgk4y59gm6uh8t5dx50mac6vazj0fewhgqd38k20"
  ]
}
```

Answer (field shape from `sendback.rs::sb_view` and `tests_sendback.rs::a_send_back_goes_from_the_code_to_the_release`, with `exit_commitment` from `testdata/public-burn-v1.json`; `privacy_report`, `fee_payer`, `privacy`, `created`, `prove_error`, `settle*`, and `deployment` omitted for brevity):

```json
{
  "success": true,
  "value": {
    "id": "sb-e2ba7765d0fbf247",
    "stage": "planned",
    "text": "Ready to send back: approve the burn in your Names Wallet.",
    "account": "Public/5DNyon1w3jf4Ai2ANzLz1bYnrkeFwuoNRmTL48FTGGb7",
    "symbol": "ETH",
    "amount_text": "0.01 ETH",
    "receive_text": "0.01 ETH",
    "relay_fee_text": "0 ETH",
    "recipient": "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d",
    "words_text": "lens · mushroom · enjoy · orient",
    "words_note": null,
    "exit_commitment": "0xe2ba7765d0fbf247044cb907a4c921c03ca316c6cfcb6323a6b5e2545ff3dfd5",
    "burn_tx": null,
    "burn_block": null,
    "leaf_index": null,
    "root": null,
    "releasable_at": null,
    "release_after": null,
    "release_delay": null,
    "claim_early_override": false,
    "seal": false,
    "released_tx": null,
    "prover_set": false,
    "receipt": null,
    "burn": {
      "can_sign": true,
      "why": null
    },
    "settle_offer": {
      "available": true,
      "reason": null,
      "helper": false,
      "helper_reason": "This computer has no proof helper for this bridge, …",
      "finish_alone": "You can finish without any service. …"
    }
  },
  "error": null
}
```

On a fresh install with no local `exit_next` record for `(account, token, denom, recipient, fee)`, `send_back_plan()` refuses if LEZ counts more burns of that denomination than Ethereum has recorded yet (`tests_sendback.rs::a_fresh_install_waits_while_lez_counts_burns_ethereum_has_not_recorded`), then scans Ethereum `StateUpdated` logs across gap rounds of 64 (`wallet::BATCH = 64`, continuing while a round finds a leaf) so an already-used exit commitment is never reused.

On send-backs returned by `send_backs()` and `send_back_status()`, `words_text` carries the 4 BIP-39 compare words and `words_note` is `null` for planned send-backs and for recovered send-backs where the withdraw-code fee choice is known: fee `0` is always choice `0`; for a non-zero menu fee, the registry must not be in partial mode, that denomination's current menu must have been read (`relay_fee_menu_read != false`), `RelayFeeMenuSet` history must have been read, the token's history must be complete (its latest event matches the vault's read current menus across every read denomination row), and either (a) for a value on the current menu, the fee's one unique position in the history equals its current position, or (b) for an earlier-menu value, the fee has one unique position in the history. For a recovered send-back where the original menu position cannot be proved, `words_text` is `null` and `words_note` explains the reason in plain language (`"the relay-fee menu history could not be read in full"`, `"the vault's current relay-fee menu could not be read"`, `"this fee sat at more than one menu position"`, or `"the history and the vault's current menu disagree"`). A `null` `words_text` never blocks proving or releasing the send-back.

3. **Build, burn, and settle (`send_back_build`, `send_back_burn`, `send_back_submit`, `send_back_settle`, `send_back_release_code`):**
   - `send_back_build(id)` returns `{ id, account, call: { program, message, accounts, fee, privacy: "bridge_public_burn" }, summary, network, deployment, message_len, wire_estimate, privacy }`. The call holds `E` and never the exit secret `k'`.
   - `send_back_burn(id, "{}")` proposes the burn to the Names Wallet. If the wallet lacks the `relayed_bridge_burn` feature (or the relay has `burns: false`), it returns `{ "needs": "names_update", "request": null, "message": "..." }` without proposing.
   - `send_back_submit(id, transaction)` submits a wallet-host-signed burn hex to `bridge_relayBurn` (refusing if `E` already appears in LEZ blocks, tested in `tests_sendback.rs::an_exit_already_burned_is_never_sent_again`).
   - **The proof helper** is found in this order: `set_release_prover`'s command, or `release-prover/release-prover.sh` beside the module's own library (it ships inside the package; no setting). Either is asked `check --image-id 0x<vault releaseImageId()> --verifier <VERSION() of the proof verifier behind the gate>` first, without a secret, and must answer `{"format":1,"ok":true,…}`; its `reason` is shown otherwise, in the plan before a burn too (`tests_sendback.rs::the_helper_inside_the_package_is_found_and_checked_against_the_bridge`). Only for v4 to v6's release program (`0x6bcbd714…`) is a command set by hand taken unasked and called without `--verifier`: their old helper has no `check` (`tests_sendback.rs::the_old_helper_is_never_started_for_another_bridge`). The proof takes a Mac with an Apple chip and macOS 14 or later: any other computer gets that as `helper_reason`, before a burn (`tests_sendback.rs::a_computer_that_cant_make_the_proof_is_told_before_the_burn`). Both get `release --secret-file /dev/stdin --eth-dest … --token … --denom … --max-relay-fee … --cfg-id … --leaves <file> --index … --relayer 0x0… --relay-fee 0 --out <folder> --image-id 0x… --prove --verifier 3.2.0`, with the secret on stdin and nowhere else, and leave `receipt.bin` and `journal.hex` in `--out`. Exit 75 becomes "This computer can't make the proof right now: …", 128 or more (or a killed helper) "The proof was stopped from outside …", both with what to do next (`jobs.rs::proof_failure`). `config()` says `helper_here` (some helper exists) and `settle_in_use` (the payout service's address).
   - `send_back_prove(id)` runs the configured `release_prover` and pipes `k'` on stdin only (`tests_sendback.rs::the_installed_prover_gets_the_secret_on_stdin_and_its_receipt_moves_the_send_back_on`). Without a configured prover it returns `{ "needs": "prover", "message" }`; nothing is written or sent.
   - `send_back_seal(id, seal)` checks the vault verifier's `verify` method (arguments: `seal`, `releaseImageId`, and the SHA-256 digest of the 256-byte release journal) via `eth_call` before saving the seal.
   - `send_back_settle(id, options_json)` hands the proof made on this computer to the payout service (`bridge_settle`, body `{vault, receipt_hex, journal_hex}`):
     - **The exit secret never leaves this computer.** There is no option for it, and no call, log line or file carries it (`tests_sendback.rs::no_request_and_no_file_ever_carries_the_exit_secret` reads every request whole). A client that still passes `{"consent": true}` gets the same answers as without.
     - No `receipt.bin` yet: with a `release_prover` set it refuses ("make the proof here first"); without one it returns `{ "needs": "prover", "request": null, "message": "This computer has no proof helper. …" }`.
     - The journal must be exactly this release's eight public values, or nothing is sent.
     - The service is asked at its own address: `set_payout_service(url)`, else the deployment's `settle_rpc`, else (a bridge added from a code with the settle flag) that code's endpoint. The LEZ endpoint is never assumed (`tests_sendback.rs::the_payout_service_has_its_own_address`).
     - **The service must be this bridge's.** Its `bridge_settleInfo` must accept `"receipt"`, name this vault in `vaults` and give the release program that the vault has on Ethereum as `release_image`; otherwise `settle_offer` is `available: false` with the reason, and nothing is sent. The receipt must be 1,001 to 348,160 bytes: a shorter one is thrown away, to be made again (`tests_sendback.rs::a_payout_service_for_another_bridge_gets_no_proof`, `::a_proof_of_the_wrong_size_is_not_sent`).
     - **A refusal is told by its `code`.** `released` (already paid, by anyone): the app looks at Ethereum and answers the released view, or says that it can't see the payment yet. Any other: the service's `reason`, "Nothing was handed over.", and with `retry: true` or code `rate_limited` that the proof is kept. Refusals and stages are the shared example file's, `web/deposit/test/vectors/payout-v1.json`.
     - **Following it (`send_back_status`):** `settle` is `{stage, text, releasable_at}` (and `error` when `failed`). `settle_note` (or `null`) says why the stage isn't known now, and when it is asked again. `settle_asked` (seconds, or `null`) is when the service took this computer's request: estimate the time from it, and never call it arrived before `stage` is `released`. `settle.stage` `released` is only the service's word (its `tx` may be null when someone else sent it): the view's `stage` becomes `released` only when Ethereum shows the payment, with the `released_tx` found there (`tests_sendback.rs::a_payment_by_someone_else_is_looked_up_on_ethereum_and_is_not_said_before`).
     - Enforces the random release delay (`[1 s, 24 h]` after `releasable_at`) unless `{"claim_early": true, "confirm_weaker": true}` is passed (tested in `tests_u5.rs`).
   - `send_back_release_code(id)` (or `release(id, options_json)` for `sb-…`) returns the full send-back view (`sb_view`) plus `release_code: "logosrel1…"` and `release_link: "https://nameswallet.app/bridge/#logosrel1…"` once the seal is verified, `releasable_at` has passed, and the random release delay has passed (or `claim_early` was confirmed).

### Flow B: Redemption pieces (`lez_blocks_status`, `plan_redeem`, `redeem`, `exits`, `release`)

Used for private accounts in Names Wallet mode and developer CLI mode:

1. **Sync LEZ bridge blocks (Names mode, `release != "never"`):** poll `lez_blocks_status()`. If the local `lez-blocks/` cache is more than 500 blocks (`BACKGROUND_THRESHOLD`) behind the tip, a background worker reads ranges of up to 100 blocks at ≤2 calls/s (`MIN_RANGE_INTERVAL_MS = 500 ms`, max 3 in flight) and reports `{ state: "reading" | "done" | "error", progress: { scanned, total, next_block, target_block, message }, error }`.
2. **Plan (`plan_redeem`):** splits `amount` into registered denominations, validates `eth_to` (EIP-55 checksum, non-zero, not the vault itself, warns on contracts and ERC-20 issuer blocklists), and selects relay fee choice (`"0"` self-relay, or `"1"..` from `relay_fee_menu`). On a bridge with proof releases the plan carries `payout: {helper, helper_reason, service, finish_alone}`, and `warnings` says before the burn when this computer has no proof helper (it can't be paid out until it has one) and when no payout service answers. In `exits()`, a burn that was rejected, cancelled or expired in the wallet has `stage: "not_sent"`: hide it; a `proposed` one carries the wallet's `wallet_phase` (`approve`, then `simulate`, `prove`, `submit`). A claim refused in the wallet takes its recorded `claim_early` back: the wait, with the time drawn before, holds again.

Request (from `tests.rs::a_redemption_plan_checks_the_recipient_and_says_the_vault_cannot_release` and `modules/fixtures/v2-demo/plan_redeem.json`):

```json
{
  "method": "plan_redeem",
  "args": ["dUSDC", "100", "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F", "1"]
}
```

Answer (excerpted from `modules/fixtures/v2-demo/plan_redeem.json`):

```json
{
  "success": true,
  "value": {
    "id": "rdm-1794576624570",
    "symbol": "dUSDC",
    "eth_token": "0xac207b9bfebf3ef7c26297ea6abadeeccc4aa71e",
    "eth_to": "0x37a46E7334Dd061E0C7E2298247EE9278d0d321F",
    "amount_text": "100",
    "receive_text": "99.5",
    "relay_fee_index": 1,
    "exits_possible": false,
    "blocked": "This vault can never release: its outbound proof image is a placeholder (demo deployment), and the outbound proof (G2) is not built. Burning here would destroy your wrapped tokens for good, so only a dry run is offered.",
    "pieces": [
      {
        "denom_index": 0,
        "denom": "100000000",
        "denom_text": "100",
        "from": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "from_kind": "private",
        "relay_fee": "500000",
        "relay_fee_text": "0.5",
        "withdraw_fee": "0",
        "receive": "99500000",
        "receive_text": "99.5",
        "exit_commitment": "0x6266d24f2203520fbab20f347080067dd45e84adb35a911f399139b38a05432a",
        "burned": false
      }
    ],
    "privacy": {
      "flow": "redeem",
      "level": "private",
      "requires_confirmation": false
    }
  },
  "error": null
}
```

3. **Burn (`redeem`):**
   - In **Names Wallet mode**, `redeem(plan_id, options_json)` proposes pieces one at a time via `propose_private_call` after re-checking on-chain burn freezes and confirming `E` does not already appear in the LEZ block cache (fail closed). On a vault where `exits_possible == false`, it builds the call and returns `{ "proposed": false, "plan", "piece", "call", "blocked" }` without proposing anything.
   - In **CLI mode**, `redeem(plan_id, options_json)` starts a multi-step `redeem-…` job running `lez-bridge burn` for each piece (forced dry run in this build).
4. **Watch exits (`exits`):** returns `{ "exits": [...] }` (plus `"gate"` when the vault uses an `L1SigGate` committee gate). Each piece has `id: "<plan_id>-<k>"`, `stage` (`planned`, `simulated`, `proposed`, `unanswered`, `burned`), `release`, and (once `releasable_at` is found in Ethereum `StateUpdated` logs) `release_after` and `release_delay`.
   A burned Names Wallet piece on a vault that releases by proof also has `can_follow: true`, and `send_back: "sb-…"` once followed.
   **When it arrives (`arrival`):** each burned row of `exits()` on a bridge with an update gate has `arrival`, and each unclaimed row of `deposits()` too (`arrival.rs`): `{ stage, at, sure, first_at, was, was_sure, was_seen, slipped, late, since, ready_at }` (`was`: what was said before the last jump of more than half an hour; tell the person, rounded as it was then: `was_sure`, and `was_seen`, when it was first shown), and for exits `{ window_s, window_end, window_is_most, update_after, vault_delay_s, vault_until, cancelled }`. `at` (Unix seconds) is an estimate from the chains as read now: the end of the gate's contest window, the vault's own delay, the random wait, and 15 minutes for the payout. It is null while no bridge update holds the burn (`stage: "update"`): updates have no fixed times, so give none (`update_after`: when an earlier update without this burn frees the gate, or null). It is null again when the update's check ended over an hour ago and nobody finished the update (`stage: "window"`, `late: true`): that has no fixed time either. Nobody can skip the vault's delay (`vault_until`), only the random wait. On a bridge with `registry().payout_service.here === false` nobody pays out: `at` less 15 minutes is then the person's own turn, not when money arrives. Until the random wait is drawn (`sure: false`) it is the latest time, so write "by about". It is null when the gate can't be read (`stage: "unread"`), after an objection (`"paused"`) or a halt (`"stopped"`): give no time then. `slipped` compares with the first estimate, kept on disk. Call a transaction complete only with the chain it is about; the transfer is complete when the payout is `released`. `arrival_new` is true until `arrival_seen(exit_id)` is called, so an arrival is also told after a restart. `lez_tx` is the burn's transaction.
   **Pay it out (`exit_follow`):** `exit_follow(exit_id)` turns that piece into a send-back record (same exit, same wallet value, same random wait, no secret kept) and answers the `send_back_status` view with `settle_offer`; use its `id` with `send_back_status`, `send_back_prove`, `send_back_settle` and `send_back_release_code` (Flow A). Calling it again answers the same record.
5. **Release a redeem piece (`release`):** for `<plan_id>-<k>`, `release(exit_id, relayer_json)` enforces the random release delay when `releasable_at` is known, then returns `available: false` (`modules/fixtures/v2-demo/release.json`):

```json
{
  "success": true,
  "value": {
    "available": false,
    "exit_id": "rdm-1794576624570-0",
    "reason": "Releasing on Ethereum needs the outbound proof (G2), which proves LEZ burns to the vault. It is not built yet, so no exit can be released today.",
    "relayer": {},
    "vault_note": "This deployment's vault is a demo whose outbound image is a placeholder: it can never release, even after G2 exists. A new vault version is needed.",
    "what_happens_next": "Once G2 runs, the vault records exit roots; after the release delay, anyone (you or a relayer, paid the fee you chose) proves your exit and the vault pays the recipient you fixed when burning."
  },
  "error": null
}
```

For `sb-…` send-back ids, `release(exit_id, relayer_json)` enforces the random release delay and returns the `send_back_release_code()` output once the seal is attached and `releasable_at` has passed (`lib.rs`, `release`).

### Taking a deposit back (`take_back_*`, `takeback.rs`)

For a deposit that never arrived on LEZ, on a bridge that was shut down for good (`windDown`) and whose last update fixed the vault's `finalState`. Tested in `tests_takeback.rs`.

| Call | Answer |
| :--- | :--- |
| `take_back_check(file)` | `file`: the deposit page's claim file (its `masterSecret` is needed), or what `lez-bridge deposit-secret` wrote (one line of hex) for a deposit this computer lists; a path or the text. Answers `{id, stage, reason, amount_text, account, nullifier, helper, helper_reason}`. `stage`: `running` (still open: claim it instead), `closing` (no final state yet, or the deposit is newer than Ethereum's final block), `paused`, `never` (a vault without `reclaim`), `ready`, `paid`; or `reading` while the vault's deposits are read. Keeps nothing. |
| `take_back_prove(file, options_json)` | `{recipient, state_file}`, both strings. `state_file`: the full path of the final state file (`next-state.bin`) the operator published; the helper refuses one that doesn't hash to `finalState`. Starts the helper's `reclaim` job (about 45 s, 2.3 GB on an M4). The master secret goes to its stdin and is never stored. `needs: "prover"` without a helper that has the reclaim program. |
| `take_backs()` | Every take-back here, newest first: `stage` is `proving`, `stopped` (with `error`), `proved`, `sealed` (with `transaction: {to, value, data}`), `paid` (Ethereum's `Reclaimed` event was found), or `unread` (with `error`). |
| `take_back_seal(id, seal)` | The Groth16 form of the proof (260 bytes), checked with a read-only `verify` against the vault's verifier; the reply has the transaction any wallet can send. |

**Limits.** The Names Wallet gives this app only `k`, a hash of the master secret, so a deposit made with the wallet needs `lez-bridge deposit-secret` first. A deposit made from a random `k` (developer mode) can't be taken back. No payout service converts a take-back proof: the last step is `public-demo/RUNBOOK.md`, section 25.


---

## Calls the Names app and earlier versions make

`rust-lib/testdata/kept-calls.json` lists every call an installed version has offered and every feature word the Names app
reads. `tests_kept_calls.rs` fails when one is gone. Add to the list at each release.

| Call | Feature | What it does |
|---|---|---|
| `address_book_list()`, `address_book_save(address, nickname)`, `address_book_remove(address)` | `address_book` | Ethereum addresses kept under a short name in `address_book.json` (mode 600), with those sent back to before. Local only. |
| `receive_remove(id)` | `receive_remove` | Removes a receive nobody deposited for (its own vault read now) or one already claimed. A private one's claim number is asked of no server: only this computer's record and kept blocks count. |
| `send_back_remove(id)` | `send_back_remove` | Removes a send-back that was paid out, or was never burned (wallet asked, blocks read). |
| `receive_claim_plan(id, options_json)` | `claim_delay` | The one random claim time of `delay.rs` in the Names app's words; `{"now": true}` records an early claim, `{"now": false}` takes it back. |
| `send_back_fee_menu(token, denom_index)`, `send_back_plan_with(token, denom_index, account, code, options_json)` | `release_fee_choice` | The vault's relay fees for an amount, and `send_back_plan` with `{"relay_fee_choice": n}`. A withdraw-to code fixes its own choice. |
| `send_back_witness(id)` | | Always refused: the exit secret is never written to a file, so there is no command to run by hand. |
| `send_back_prove_with(id, options_json)` | | `send_back_prove(id)`; refused with a `relayer` or a `relay_fee`. |
| `release_relayer_info(url)`, `release_relayer_hand(id, url)`, `release_relayer_daemon(action, options_json)` | | Always "not in this version". Nothing is sent or started. |

Every remove answers `{removed, id, code, text, checked}` and keeps the row in `positions.json` (`removed_deposits`,
`removed_send_backs`), so no key is handed out twice and a late deposit brings its receive back.

## 4. Position recovery

Sources: `modules/lez_bridge/rust-lib/src/lib.rs` (`recover`, `recover_exits`), `modules/lez_bridge/rust-lib/src/names_mode.rs` (`names_recover`, `names_recover_exits`), `modules/lez_bridge/rust-lib/src/lez_blocks.rs` (`sync_foreground`, `find_commitments`), `modules/lez_bridge/rust-lib/src/receive.rs` (`recheck_claimed_nullifier`), `modules/lez_bridge/rust-lib/src/jobs.rs` (`adopt`, `ended_unwatched`), `modules/lez_bridge/rust-lib/src/relayed.rs`, `modules/lez_bridge/rust-lib/src/sendback.rs`.

### What `recover(account, gap_limit)` rediscovers

Request (from `tests_names.rs` and `modules/fixtures/v2-demo/recover__names.json`):

```json
{
  "method": "recover",
  "args": ["2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC", "20"]
}
```

- **Names Wallet mode (`names_recover`):** rediscovers **deposits** for `account` (`Private/<id>` or `Public/<id>`) on the **active deployment** from the wallet's recovery phrase alone.
  - For every registered `(token, denomination)` on the active deployment, the module requests `app_secret` (`scope: "RFP022/deposit"`, `tag: "RFP022/ck"`) in batches of **64** (`wallet::BATCH = 64`), recomputes each deposit commitment `C`, and matches against the vault's Ethereum `Deposit` events.
  - Matched deposits are written to `positions.json` with `key_index`, `derivation: "names-app"`, `nullifier`, `nullifier_pre_fix`, `chain_id`, `vault`, and `deployment` — **never storing the secret `k`**.
  - For every recovered or stored deposit of `account`, `recover()` checks its claim nullifier PDA on LEZ (`recheck_claimed_nullifier`), marking it `claimed: true` when spent (so deposits claimed before a restore come back as `claimed`, not `waiting`/`claimable`) and clearing stale `claimed: true` flags when empty (unless a local claim job confirmed it).
- **CLI wallet mode (`recover` in `lib.rs`):** seed derivation is **not implemented** in CLI mode (`"seed_recovery": { "available": false }`). `recover()` checks the LEZ claim nullifier for every stored deposit of `account` in local `positions.json` (marking spent deposits `claimed: true` and clearing stale unconfirmed `claimed: true` flags), matches them against the vault's `Deposit` events, and answers with **`found_on_this_computer`** (not `found`), with **no `exits` key**.

Example answer in Names Wallet mode (trimmed from `modules/fixtures/v2-demo/recover__names.json`, verified in `tests_names.rs`):

```json
{
  "success": true,
  "value": {
    "account": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
    "gap_limit": 20,
    "scheme": "names-app:lez_bridge",
    "wallet_calls": 6,
    "found": [
      {
        "id": "dep-188c6f3a5a40",
        "symbol": "dUSDC",
        "denom": "100000000",
        "denom_text": "100",
        "account": "2if1EJVcZwFT3oXxF4uewB2mk2XDXpmCWwTtBwUQ6HUC",
        "account_kind": "private",
        "derivation": "names-app",
        "key_index": 0,
        "leaf_index": 1,
        "block": 12122994,
        "source": "recovered",
        "stage": "waiting"
      }
    ],
    "scanned": [
      { "symbol": "dUSDC", "denom": "100000000", "to_index": 64 }
    ],
    "seed_recovery": {
      "available": true,
      "reason": "Deposits are found again from your Names Wallet's values (restored with its recovery phrase) and the vault's public events; whether each is claimed shows when you open its claim."
    },
    "exits": {
      "available": true,
      "method": "recover_exits",
      "reason": "Unredeemed burns are recovered with recover_exits(account, eth_dests, gap_limit): give the Ethereum withdrawal address(es) you sent back to (1 to 8), because nothing on chain names the recipient."
    }
  },
  "error": null
}
```

### What `recover_exits(account, eth_dests, gap_limit)` rediscovers

In Names Wallet mode, `recover_exits()` rediscovers **unredeemed burns** (public send-backs and private redemption pieces) on the **active deployment** from the wallet's recovery phrase **plus the Ethereum withdrawal address(es) the person sent back to**.

Why the Ethereum address(es) are required: on LEZ, the bridge program's `Exited` event carries only `{eth_token, denom_index, exit_commitment}`, and the Ethereum vault's exit leaves are hashes. Nothing on chain names the Ethereum recipient, while both the `RFP022/exit` derivation context and the exit commitment `E` include the recipient and max relay fee. In this module, recovery "from credentials alone" therefore means **Names Wallet credentials plus the Ethereum withdrawal address(es) you sent back to** (the same input as `lez-bridge recover --eth-dest 0x…`).

Request (from `tests_sendback.rs` and `modules/fixtures/v2-demo/recover_exits.json`):

```json
{
  "method": "recover_exits",
  "args": [
    "Public/5DNyon1w3jf4Ai2ANzLz1bYnrkeFwuoNRmTL48FTGGb7",
    "[\"0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d\"]",
    "20"
  ]
}
```

- **Inputs (all strings):**
  - `account`: `Public/<id>` (rebuilds send-backs in `positions.json["send_backs"]`, followable and releasable via `send_back_status()`, `send_back_prove()`, `send_back_settle()`, `send_back_release_code()`) or `Private/<id>` / bare `<id>` (rebuilds display-only redemption pieces in `positions.json["redeems"]`, shown in `exits()`).
  - `eth_dests`: JSON array string of **1 to 8** Ethereum `0x` addresses (EIP-55 checksum checked when mixed-case; zero address and the vault address itself are refused; duplicates are collapsed).
  - `gap_limit`: integer string in **`1..=1000`** (same as `recover()`).
- **Approval gate:** asks once for the Names Wallet `RFP022/exit` secret scope (`{ "needs": "secret", "request": ..., "message": ... }`) when not yet approved.
- **LEZ block cache sync (`"reading"` state) & graceful fallback:** syncs the active deployment's LEZ block cache via `lez_blocks::sync_foreground` (never `lez::scan_blocks` or `sb_seen`). While catching up, returns `reading: { scanned, total, next_block, last_block, target_block, message, ... }` and an empty `found` list; poll `recover_exits()` again until `reading` is `null`. If LEZ cannot be read, `recover_exits()` does not fail the whole call: it completes the Ethereum pass, only raises `exit_next` keys that already exist (never creating new `exit_next` keys from vault findings alone, so `send_back_plan()` keeps refusing while LEZ has unrecorded burns), and returns those findings along with a plain `note` / `notes` entry explaining that burns not yet recorded on Ethereum may be missing and that new exit key indexes were not saved until recovery runs again once LEZ answers. If the registry is partial (the Ethereum vault read failed, so no `relay_fee_menu` is available), `recover_exits()` uses any readable `RelayFeeMenuSet` vault logs for the tokens that have them (treating each token's latest event returned as its current menu for scanning and `fee_from` labelling, while leaving `fee_choice: null` and `words_text: null` for non-zero menu fees since the vault's current menu could not be read; fee `0` stays choice `0`) and notes that menus from vault logs were tried only for the tokens that had logs while only fee `0` (self-relay) was tried for tokens without logs (or for all tokens if no scanned token had logs).
- **Two-chain matching:** reads the vault's `RelayFeeMenuSet` log history once per deployment (from `vault_create_block` to `latest` via `eth::read_logs_range_with_spans`, after `RFP022/exit` approval), then derives `app_secret` (`RFP022/exit` / `RFP022/ek`) candidates across every registered `(token, denomination)` × each given address × fee `{0, current relay_fee_menu values (keeping their choice numbers), up to the 16 newest other distinct values listed in earlier RelayFeeMenuSet events for that denomination (marked fee_choice: null and fee_from: "earlier menu")}` in gap rounds of **64** (`wallet::BATCH`). Cost: one Ethereum log read per deployment, and extra wallet calls for each additional historical fee candidate. If the menu history cannot be read (RPC failure or malformed event data, including an inner menu of more than 4 values, a `0` inside a menu, or a repeated value in one menu), `recover_exits()` does not fail: it falls back to the current menu plus `0` and explains why in `note` / `notes`. Outside partial mode, history completeness is decided once per token over every denomination row whose menu was read (`menus_match_current`, skipping rows marked `relay_fee_menu_read: false` such as a vault denomination LEZ does not list yet); the all-empty shortcut applies only to tokens with no `RelayFeeMenuSet` events at all. If a token fails that check (a non-empty read current menu with no events, or a token with events whose latest event differs from the read current menus, including when the current menu is now empty), `recover_exits()` adds a plain note that the RPC's log history looks incomplete (an RPC that kept the latest event but pruned older ones is not detected) and withholds compare words for that token's menu fees. In partial-registry mode (vault read failed) and on any denomination row marked `relay_fee_menu_read: false`, compare words for non-zero menu fees are withheld (`words_text: null` with a note that the vault's current relay-fee menu could not be read; fee `0` stays choice `0`); a later normal run fills them in only when it confirms one choice. Matching runs in two passes:
  1. **Ethereum pass:** every vault exit leaf from `StateUpdated` logs (`sb_updates_typed`). For each vault match, checks `releaseNullifierSpent` on Ethereum and drops already-paid releases (while still counting their indexes toward gap rounds and raising `exit_next`).
  2. **LEZ pass:** all cached bridge blocks in one multi-commitment lookup (`BlockCache::find_commitments`, returning the **latest** block holding each `E`) for burns not yet recorded in an Ethereum vault update.
- **Rebuilt records:**
  - `Public/` accounts: id `sb-<E[..16]>`, all `send_back_plan()` fields plus `burn_block`, `scanned_to = burn_block`, and `words_note` (never storing the exit secret `k'`). Stage is `"burned"` when its leaf is already in a vault update (subsequent `send_back_status()` fills `root`, `releasable_at`, and moves it on), or `"checking"` with `burn_check_vault: true` when found only in a LEZ block (since there is no `burn_tx`, it settles by the Ethereum vault/gate check). Compare words (`words_text`) stay choice `0` for fee `0` (self-relay), and for a menu fee are rebuilt (with `words_note: null`) only outside partial mode on a denomination row whose current menu was read (`relay_fee_menu_read != false`), when `RelayFeeMenuSet` history was read, the token's history passes the per-token completeness check above, and either (a) for a value on the current menu, its one unique position in the history equals its current position, or (b) for an earlier-menu value, it has one unique position in the history; otherwise `words_text` is `null` and `words_note` states the reason: `"the relay-fee menu history could not be read in full"` (the log read failed, a log was malformed, or the token has no events), `"the vault's current relay-fee menu could not be read"` (partial-registry mode or a denomination row marked `relay_fee_menu_read: false`), `"this fee sat at more than one menu position"` (the fee moved across events), or `"the history and the vault's current menu disagree"`.
  - `Private/` accounts: plan fields (`id`, `symbol`, `eth_token`, `eth_to`, `exits_possible`, `wallet: "names"`) and piece fields (`exit_commitment`, `release_nullifier`, `key_index`, `index_key`, `burned: true`, `burn_block`, and non-null `request: "recovered"` so `redeem()` never proposes it again). Display-only in `exits()`, as today.
- **Targeted repair of stored records:** `recover_exits()` deduplicates by `exit_commitment` across both `send_backs` and `redeems`, raises `exit_next` past the highest matched index (including paid releases) under both key formats (`sendback/…` and `exit/…`) when LEZ is readable — or raises only already-existing `exit_next` keys without creating new ones when LEZ is unreadable — and **never touches any other stored record** except three narrow repairs:
  1. A stored send-back at `"reverted"` whose exit leaf is in an Ethereum vault update, or whose `burn_tx` receipt (`getTransactionReceipt`, where the network serves receipts) says `success: true`, moves to `"burned"` with its `burn_block` so `send_back_status()` takes it on; the answer lists it in `repaired` with `note: "this send-back was shown as reverted; its burn did apply"` and marks the entry in `found` with `repaired: true` and `repair_note`. When receipts are not served, `recover_exits()` falls through to the Ethereum vault leaf evidence. A genuinely reverted send-back is left untouched.
  2. A stored redeem piece at `"unanswered"` whose exit commitment is found in a LEZ block gets `burned: true` and its `burn_block`, and is listed in `repaired`.
  3. A stored send-back with `source == "recovered"` and `words_text == null` (for example, recovered while `eth_getLogs` failed, in partial mode, on an unread menu row, or during the 30 s skew after a menu change) whose later recovery run confirms a withdraw-code fee choice gets its `words_text` filled in, its stored `words_note` cleared to `null`, and — if its stored `fee_choice` is `null` — its `fee_choice` and `fee_from` set to the values a freshly recovered record would get for that confirmed choice (for a current-menu fee, the confirmed `fee_choice` and `fee_from: null`; for an earlier-menu fee, `fee_choice: null` and `fee_from: "earlier menu"`); the answer lists it in `repaired` with `note: "compare words filled in from the relay-fee menu history"` and marks the entry in `found` with `repaired: true` and `repair_note` (a run that repairs both a `"reverted"` record and its missing words lists both entries in `repaired`). If the run read the token's menu history in full (passing the per-token completeness check) and read that row's menu (not partial mode, and `relay_fee_menu_read != false`) and words remain unconfirmed, `words_note` is refreshed to the new run's note without changing any other field or adding an entry to `repaired`; otherwise the stored `words_note` is left unchanged. Nothing else in the stored record changes, and a non-null `words_text`, a numeric `fee_choice` (along with its `fee_from`), or any record whose `source` is not `"recovered"` is never modified.
  - When both repairs happen on the same send-back in one run, `repaired` lists both entries and `found[].repair_note` holds the two notes joined with `"; "`.

Example answer (`modules/fixtures/v2-demo/recover_exits.json`):

```json
{
  "success": true,
  "value": {
    "account": "5DNyon1w3jf4Ai2ANzLz1bYnrkeFwuoNRmTL48FTGGb7",
    "account_kind": "public",
    "eth_dests": ["0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d"],
    "gap_limit": 20,
    "scheme": "names-app:lez_bridge",
    "reading": null,
    "found": [
      {
        "id": "sb-e2ba7765d0fbf247",
        "kind": "send_back",
        "stage": "burned",
        "amount": "0.01 ETH",
        "symbol": "ETH",
        "denom": "10000000000000000",
        "denom_text": "0.01",
        "recipient": "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d",
        "fee_choice": 0,
        "fee_from": null,
        "max_relay_fee": "0",
        "key_index": 0,
        "exit_commitment": "0xe2ba7765d0fbf247044cb907a4c921c03ca316c6cfcb6323a6b5e2545ff3dfd5",
        "burn_block": 120,
        "leaf_index": 0,
        "source": "vault_and_lez",
        "added": true,
        "repaired": false,
        "repair_note": null
      }
    ],
    "added": 1,
    "repaired": [],
    "paid_dropped": 0,
    "note": null,
    "notes": [],
    "scanned": {
      "eth_exit_leaves": 1,
      "lez_blocks": { "from": 1, "to": 500, "bridge_blocks": 1 },
      "combinations": [
        {
          "symbol": "ETH",
          "denom": "10000000000000000",
          "denom_text": "0.01",
          "recipient": "0x68B54942A37aE5ceBA34D47eFB8d33a293d3975d",
          "fee_choice": 0,
          "fee_from": null,
          "max_relay_fee": "0",
          "to_index": 64
        }
      ]
    },
    "wallet_calls": 3,
    "limits": [
      "Recovery needs your Names Wallet credentials plus the Ethereum withdrawal address(es) you sent back to (1 to 8 addresses): nothing on chain names the Ethereum recipient.",
      "Fee choices from every relay-fee menu the vault's history shows (up to 16 newest earlier values per token and denomination, plus the current menu and 0 for self-relay) are tried, at the cost of one Ethereum log read per deployment and extra wallet calls for any earlier menu values. If the menu history cannot be read or is malformed, recovery falls back to the current menu plus 0 and says so. If a token has events whose latest event differs from its read current menus (including when the current menu is now empty), or has no events while a read current menu is non-empty, recovery notes that the RPC's log history looks incomplete (an RPC that kept the latest event but pruned older ones is not detected). Compare words for menu fees are withheld when the history or the vault's current menu could not be read, the history looks incomplete, or a fee moved position (fee 0 stays choice 0); a later run fills in missing words once confirmed, and filled-in words are final (a later run with fuller history does not take them back).",
      "A burn's result is decided from its Logos transaction receipt where the transaction hash is known and the network gives receipts, otherwise from the Ethereum vault/gate check (never from the account balance). A burn that was included in a Logos block but reverted is found too: for a public send-back it starts in the checking stage without a transaction hash and settles by the Ethereum vault/gate check (on a bridge without a committee gate, such a burn that didn't apply stays in checking, even where the network serves receipts); for a private account it is listed as burned on Logos (found by recovery) until Ethereum records it."
    ]
  },
  "error": null
}
```

### The gap limit

`gap_limit` must be an integer string in **`1..=1000`** (`"20"` is the mini-app default). In Names Wallet mode, for each scanned tuple, both `recover()` and `recover_exits()` advance in batches of 64 until at least `gap_limit` unused indexes follow the highest matched index (or past `gap_limit` when nothing is found). If scanning hits the 8 s budget (Ethereum logs in `recover()`, or LEZ blocks in `recover_exits()`), the call returns `reading: { scanned, total, message, ... }` and an empty `found` list (or `found_on_this_computer` in CLI mode); re-call until `reading` clears.

### What `recover()` and `recover_exits()` cannot rediscover (limits)

Say these plainly to users in your UI:

1. **Ethereum withdrawal address(es) are required for burns:** `recover_exits()` needs your Names Wallet credentials **plus** the Ethereum withdrawal address(es) you sent back to (1–8 per call). An address that is not given finds nothing.
2. **Relay-fee menu history, compare words, and cost:** `recover_exits()` tries `0` (self-relay), each value in the vault's current `relay_fee_menu` (with its choice number), and up to the 16 newest other distinct values any earlier `RelayFeeMenuSet` event listed for that denomination (marked `fee_choice: null`, `fee_from: "earlier menu"`, with a plain note if older values past 16 were skipped). That costs one Ethereum log read per deployment, and more fee candidates mean more wallet calls. If the menu history cannot be read or is malformed (RPC error, bad ABI offsets/lengths, >4 choices in a menu, `0` in a menu, or a repeated value), `recover_exits()` falls back to the current menu plus `0` and states why in `note` / `notes`. In a partial registry where the vault's direct `relay_fee_menu` could not be read, the note says menus from vault logs were tried only for the tokens that had logs (and only fee `0` for tokens without logs), and compare words for non-zero menu fees are withheld (`words_text: null`, with a note that the vault's current relay-fee menu could not be read; fee `0` stays choice `0`); a later normal run fills them in only when it confirms one choice. Outside partial mode, completeness is decided once per token over every read denomination row (skipping unread `relay_fee_menu_read: false` rows such as vault denominations LEZ does not list yet, with the all-empty shortcut applying only to tokens that have no events at all): if a token fails that check, `recover_exits()` notes that earlier-menu exits may not have been tried because the RPC's log history looks incomplete and withholds compare words for that token's menu fees. **Known limits:**
   - **Silently pruned older events (history & compare words):** the completeness check and rebuilt `words_text` assume a complete history; an RPC that kept the latest event for a token (matching the current menu) while silently dropping older `RelayFeeMenuSet` events is not detected. For example, if event 1 `[a, b]` was dropped while event 2 `[b, c]` and event 3 `[c]` remain, fee `b` gets choice-1 words even though the original send used choice 2. The release itself is not affected (`exit_commitment` and the release proof bind the fee amount, not the compare words).
   - **With LEZ unreadable, only 3 denominations' menus are read:** when LEZ cannot be read, the registry reads at most 3 denominations' relay-fee menus per token from the vault, so a 4th or later denomination has `relay_fee_menu_read: false`: it is tried only with its `RelayFeeMenuSet` history values (plus fee `0`), its history is not checked for completeness, and non-zero menu fees on that row get `words_text: null` (with a note that the vault's current relay-fee menu could not be read); a later normal run fills them in only when it confirms one choice.
   - **One-off false "incomplete" note just after a menu change:** the cached registry can be up to 30 s old and the log and registry RPC providers can sit at different heads, so a one-off false "log history looks incomplete" note can appear immediately after `setRelayFeeMenu`; re-running once both views catch up clears it and fills in any missing `words_text` on stored recovered send-backs.
   - **Filled-in compare words are final:** once `words_text` is non-null (whether written on the first recovery run or filled in by a later run), a subsequent run with fuller history does not overwrite or take it back. If an earlier run filled in words from a silently pruned history where a fee's movement was hidden, a later run that sees the missing older event will not clear or change those words (the release itself is unaffected).
   - **Records already recovered by older builds with non-null words keep their old words:** `recover_exits()` deduplicates by `exit_commitment` (`E`) and never overwrites a non-null `words_text` or any non-recovered record (it only fills in `words_text` and clears `words_note` when `source == "recovered"` and `words_text == null`, apart from the targeted `"reverted"` repair), so a send-back already recovered with words by an older build keeps whatever `words_text` it originally saved.
3. **How a burn's result is decided & reverted LEZ burns:** a burn's result is decided from its LEZ transaction receipt (`getTransactionReceipt`) where `burn_tx` is known and the LEZ network serves receipts, otherwise from the Ethereum vault/gate check (`recorded` once the exit leaf appears in a vault update, or `reverted` once a committee gate's finalized checkpoint passes `burn_block` without it) — never from the account's token balance. **Known limit:** on any bridge without a committee gate (v5 and older, where `probe_committee_gate` finds none), a burn that was included on LEZ but didn't apply stays in `"checking"` (with a plain note saying so) whenever the LEZ network does not serve receipts (such as LEZ v0.4.0-rc3) **or** the record has no `burn_tx` (rebuilt by recovery or found by scanning after an ambiguous post, even on a network that serves receipts). In `recover_exits()`, whole-block matching finds included-but-reverted LEZ burns too: for a public send-back it starts in `stage: "checking"` (`burn_check_vault: true`, no `burn_tx`) and settles by the Ethereum vault/gate check; for a private account it is listed as `"Burned on LEZ (found by recovery)"` until Ethereum records it.
4. **CLI wallet mode and non-active deployments:** `recover_exits()` requires Names Wallet mode (in developer CLI mode, restore a backup of `positions.json` or use `lez-bridge recover --eth-dest 0x…`, noting the CLI writes only its own cache). Both `recover()` and `recover_exits()` scan only the currently active deployment — switch with `bridge_use()` or `use_deployment()` and run once per deployment (which also repairs legacy pre-2026-11-15 deposits with no saved `deployment` field).
5. **Random-secret deposits:** deposits made in CLI mode (`make_deposit_request()` in `cli` mode) or on the web deposit page with a standalone claim file do not come from `app_secret`. Restore a backup of `positions.json` by copying the file back into `<data>/positions.json` (not through `import_deposit()`). Individual secrets can be added via `import_deposit()` — which takes `{"secret", "account", "token", "denom_index"}`, needs the `lez-bridge` CLI, and stores `secret` in `positions.json` in any wallet mode — and standalone claim files are loaded via `relayed_claim_check()`.
6. **Never-mined deposit requests and local privacy delay draws:** requests never sent on Ethereum have no `Deposit` event on chain; `claim_after`, `release_after`, and `claim_early` are strictly local, so a recovered position gets a fresh random privacy delay on a new computer.

### Resuming work in flight after a restart (no double-sends)

Every state-changing operation writes a durable marker **before** calling out to the CLI, Names Wallet, or relay, so a crash or restart mid-call cannot silently execute anything twice:

| Flow | Persisted before send | On restart / retry |
| :--- | :--- | :--- |
| **CLI jobs** (`jobs.rs`) | `jobs/<id>.json` written before spawning the CLI process. | `Bridge::default` calls `Jobs::adopt`. Live PIDs are re-watched. Dead unwatched jobs are settled strictly from their log: `done` only if `applied in block ` or `dry run: simulated in `, `failed` if `Error:`, else **`unknown`** (never guessed). A new real `claim()`, `redeem()`, or `admin_action()` refuses while an `unknown` real job exists for that subject. |
| **Names private claims** (`names_mode.rs`) | `wallet.json["private_uncertain"]["claim:<id>"] = now_ms` written before `propose_private_call`. | If the wallet answers `NoAnswer` or the module crashes, `claim()` refuses to propose again for **11 minutes** (`UNCERTAIN_MS`) unless `{"after_uncertain": true}` is passed. Cleared on definitive refusal/busy, or replaced atomically by a `wr-<ts>` job on success. A running `wr-` job is returned idempotently. |
| **Names private burns** (`names_mode.rs`) | `piece["request"] = "unanswered"` in `positions.json` **and** `wallet.json["exit_next"]` advanced before `propose_private_call`. | On `NoAnswer` or crash, that piece stays `stage: "unanswered"` in `exits()` for good (no 11-minute lapse or `after_uncertain` retry), is never proposed again, and its `key_index` is never reused; tell the user to reject it in the Names app and make a new redemption plan. Reverted only on definitive refusal/busy. |
| **Relayed public claims** (`relayed.rs`) | (a) `wallet.json["relay_uncertain"]["declare" \| "propose:<id>"]` before `declare_programs` / `propose_relayed_call`. (b) `may_have_posted: true` + `posted_at` + `post_block` in `wallet.json["relayed_jobs"]` before `bridge_relayClaim`. | (a) Returns `{ "needs": "uncertain", "uncertain", "lapses_at", "message" }` for 11 minutes unless `{"after_uncertain": true}` is passed. (b) On restart or ambiguous relay error, `relayed_claim_status()` checks the nullifier PDA on LEZ first, checks account/payer nonces, and requires **both 5 LEZ blocks (`CONFIRM_PATIENCE_BLOCKS`) and 75 s (`CONFIRM_PATIENCE_MS`)** (plus a 150 s `RELAY_CALL_TIMEOUT_MS` floor on restart) before allowing a re-post, capped at **3** ambiguous rounds (`MAX_AMBIGUOUS_ROUNDS`). |
| **Send-back burns** (`sendback.rs`) | (a) `request: "unanswered"` + `stage: "approve"` before `propose_relayed_call`. (b) `burn_may_have_posted: true` + `burn_posted_at` in `positions.json` before `bridge_relayBurn`. | (a) Leaves this send-back `"unanswered"` for good (no 11-minute lapse or `after_uncertain` retry; approving it later sends nothing because the module never learned the request id): tell the user to reject it in the Names app and start a new send-back. (b) Scans LEZ blocks for `E` and requires 5 LEZ blocks + 75 s patience (capped at 3 rounds) before any retry. Already-burned and reverted exits are never posted again. |
| **Send-back settlement** (`sendback.rs`) | `settle_may_have_posted: true` + `settle_posted_at` + `settle_post_block` before `bridge_settle`. | Checks `releaseNullifierSpent` on Ethereum first; requires **both 6 Ethereum blocks (`SETTLE_PATIENCE_BLOCKS`) and 75 s (`SETTLE_PATIENCE_MS`)** (plus 150 s floor on restart) before allowing retry (capped at 3 rounds). |

---

## 5. Errors and retries

Sources: `modules/lez_bridge/rust-lib/src/lib.rs`, `modules/lez_bridge/rust-lib/src/text.rs`, `modules/lez_bridge/rust-lib/src/relayed.rs`, `modules/lez_bridge/rust-lib/src/wallet.rs`, `modules/lez_bridge/rust-lib/src/lez.rs`, `modules/lez_bridge/rust-lib/src/retry.rs`, `modules/lez_bridge_ui/qml/logic.mjs`.

### Error shapes

1. **Top-level failure envelope** (every method):

```json
{
  "success": false,
  "value": null,
  "error": "This deposit is waiting its random privacy delay until 14 Nov 02:28 UTC (in 13 h). Waiting a random time makes it harder to guess which deposit is yours among others of the same amount. To claim earlier, choose claim_early and confirm what it leaks (claim_early: true, confirm_weaker: true). Nothing was sent."
}
```

When the single-concurrency lock is held, `"busy": true` is also set (see Section 0).

2. **Inner structured `error` object** (`claim_plan()`, `job()`, `relayed_claim_check()`, `relayed_claim_status()`, `bridge_check()`, `send_back_check()`), example from `modules/fixtures/v2-demo/relayed_claim_check__not_final.json` (verified by `tests_relayed.rs::each_refusal_says_what_happened`):

```json
{
  "success": true,
  "value": {
    "ok": false,
    "network": "LEZ 0.4 · bridge test network",
    "wording": "The wallet signs the claim; the bridge's relay sends it and pays the fee.",
    "error": {
      "code": "not_final",
      "message": "This deposit is not final on Sepolia yet (block 12131204, final up to 12131150). That takes about 15 minutes after the deposit; try again in about 11 minute(s)."
    }
  },
  "error": null
}
```

CLI and native claim diagnostics also include `"local_only": true` when the check failed on this computer before anything was sent (`"local_only": false` for `reverted`, meaning an on-chain transaction was included and reverted). Note that on-chain private claim refusals print only `"claim refused"` on LEZ; detailed codes are computed locally and never leave the device (`privacy.rs`).

### Answers that mean nothing was sent (safe to fix or retry)

| Source / code | Meaning | What an app should show |
| :--- | :--- | :--- |
| Top-level `busy: true` (`scaffold_busy`) | Another call holds `lez_bridge`'s single lock; no module code ran. | Quiet retry for read-only calls (`RETRY_SAFE`); short "Busy, try again" for actions. |
| Wallet `Fail::Busy` / `Fail::Unreachable` / `Fail::Refused` | Names Wallet rejected before taking the call, is busy (retried internally at 2, 4, 6, 8 s up to 30 s), or is not running (30 s cooldown). | For busy: "Your Names Wallet is busy; try again." For unreachable: "Open the Names app." Never say "install" on busy. |
| LEZ `Problem::is_not_sent()` (`rate_limited` 429, `relay_busy` 503, 502/503 "nothing was sent", Cloudflare 521/522/523/525/526/530, DNS/connection refused) | Request provably never reached submission. | Plain network wait note ("LEZ is not answering right now; the app will keep trying") with growing backoff (`2, 5, 10, 20, 30, 60 s`). Never show raw URLs, HTTP status codes, or JSON errors (`retry.rs`). |
| `not_final`, `root_not_attested`, `anchor_not_finalized` | Deposit is not yet finalized on Ethereum or not yet under an anchor/recorded root on LEZ. | "Not final enough yet" — tell the person to wait and offer Retry. |
| `minting_ended` | The bridge has wound down: LEZ takes no more claims. | Don't retry; the deposit can only be taken back on Ethereum. |
| `minting_frozen`, `minting_frozen_token`, `burning_frozen` | Bridge or token is paused by admin. | Tell the person the deposit/balance is safe and to retry after unfreeze. |
| `already_claimed` | Claim nullifier is already spent on LEZ (already-burned exits refuse with plain text rather than an error code). | Tell the person it is already done; refresh holdings/status. |
| `bad_file`, `private_account`, `other_chain`, `other_vault`, `cfg_mismatch`, `token_not_registered`, `bad_denomination`, `wrong_amount`, `wrong_leaf`, `not_in_vault`, `leaves_mismatch`, `proof_invalid`, `no_bridge`, `wrong_chain`, `bridge_unreadable`, `bad_config`, `unknown_deployment`, `no_deposit`, `wrong_account` | Local validation or on-chain pre-check failed before signing or sending. | Show the plain `message` (and title as in `logic.mjs` `errorTitle` / `relayErrorTitle`) so the user can fix the file, account, deployment, or RPC. |
| `no_relay`, `relay_other_bridge`, `relay_cap`, `relay_funds`, `relay_refused`, `relay_unavailable`, `eth_unreachable`, `unreachable` | Relay or RPC unavailable or at cap; nothing sent. | Show the plain message and (for public claims) mention waiting or self-paid CLI claim. |
| `float_empty`, `not_loopback`, `wallet_missing`, `cli_error`, `job_error`, `claim_early_unconfirmed` | Local CLI/sponsoring/privacy-gate refusal before send. | Show `message`; for `claim_early_unconfirmed`, show the leak confirmation checkbox. |
| `wallet_check`, `wallet_rejected`, `wallet_no_answer` (expired in `approve`) | Wallet check refused, user rejected, or approval request expired before signing. | "Nothing was signed or sent." For `wallet_check`, tell the user to open the Names app for details. |
| `cancel_job()` with `submitted_already: false` | Job stopped before reaching `submit`. | "Cancelled; nothing was sent." |

### Answers that mean it may have been sent (do NOT retry blindly)

| Source / code / state | Why outcome is uncertain | What an app should show & do |
| :--- | :--- | :--- |
| `needs: "uncertain"` (`relayed_claim()`) or `Fail::NoAnswer` on `claim()` | Names Wallet timed out or dropped the connection mid-proposal; the approval sheet may still be sitting in the Names app. | Tell the person to open the Names app and check/reject any pending sheet there. Do **not** auto-retry; `{"after_uncertain": true}` and the 11-minute lapse apply **only** to `claim()` and `relayed_claim()` (pass `{"after_uncertain": true}` only after explicit user action, or wait 11 min). |
| `Fail::NoAnswer` on `send_back_burn()` (for `redeem()`, see `stage: "unanswered"` below) | Names Wallet timed out mid-proposal; the burn stays `"unanswered"` for good (no 11-minute lapse or `after_uncertain` retry), and approving it later sends nothing because the module never learned the request id. | Tell the person to reject it in the Names app and start a new send-back. Never auto-retry. |
| `stage: "unanswered"` (`exits()`) / `Fail::NoAnswer` on `redeem()` | A Names private burn proposal got no answer; the piece stays `"unanswered"` for good (no 11-minute lapse or `after_uncertain` retry) and its `key_index` is never reused. | Tell the person to reject it in the Names app and make a new redemption plan; this piece will never be re-proposed. |
| `wallet_failed` | Mirrors the Names Wallet's own `failed` state, which this module cannot place before or after the wallet's send. | Tell the person to open the Names app to see what happened (and check holdings/status before trying again). |
| `may_have_posted` / `burn_may_have_posted` / `settle_may_have_posted` (timeout, HTTP 500, bare 502, non-busy 503, 504, 520, garbage reply, or crash mid-post) | Relay or settlement call may have submitted the transaction before the connection failed. | Keep polling `relayed_claim_status()` / `send_back_status()`. The module waits for chain confirmation (nullifier/blocks/nonces + 5 LEZ blocks or 6 ETH blocks + 75 s) automatically. |
| `relay_ambiguous_capped` / `relay_once` | Ambiguous posts hit the 3-round cap or the relay reported `"already relayed"`. | Show the plain guidance: check holdings / wait before retrying or claiming self-paid. |
| `cancel_job()` with `submitted_already: true` | CLI job was cancelled during `submit` or `confirm`. | Warn that the transaction may still land; tell the user to check holdings/deposits. |
| CLI job `state: "unknown"` | Module restarted while CLI ran and its log neither proved inclusion nor printed `Error:`. | Show "Outcome unknown"; ask the person to check deposits/holdings before retrying. |
| `reverted` (`local_only: false`) | Transaction was included on chain and reverted (for example, state changed after check). | Show "Included, then refused"; ask the person to check holdings before trying again. For a send-back, `reverted` is a **final stage** (it does not reset to `planned` because the relay will not post the same exit again): `send_back_burn()` / `send_back_submit()` refuse and tell the user to start a new send-back (`send_back_plan()` creates a new exit at the next index). |
| `landed_or_used` | Account nonce moved during a relayed claim while nullifier stayed unspent. | Ask the person to check recent account activity and re-check the claim file. |

### Auto-retry rules for apps

Only retry **read-only** calls automatically when the module returns `busy: true` or the Basecamp host is restarting. `modules/lez_bridge_ui/qml/logic.mjs` defines the exact allowlist (`RETRY_SAFE`):

`config`, `registry`, `deposits`, `holdings`, `jobs`, `job`, `accounts`, `exits`, `admin_status`, `admin_eth_plan`, `admin_eth_pending`, `wallet_status`, `wallet_request`, `wallet_request_now`, `privacy_report`, `relayed_claim_check`, `relayed_claim_check_with`, `relayed_claim_status`, `relayed_claims`, `claim_plan`, `plan_deposit`, `plan_redeem`, `lez_blocks_status`, `eth_module_status`.

Never auto-retry `claim`, `redeem`, `relayed_claim`, `relayed_claim_submit`, `send_back_burn`, `send_back_submit`, `send_back_settle`, `admin_action`, or `wallet_connect`.

---

## 6. Testing an integration

Sources: `modules/lez_bridge/rust-lib/Cargo.toml`, `modules/lez_bridge/rust-lib/src/tests*.rs`, `modules/lez_bridge_ui/logic.test.mjs`, `modules/fixtures/v2-demo/`, `modules/journeys/README.md`, `modules/build-lgx.sh`, `modules/tests/logosctl-e2e.sh`, `modules/tools/record-fixtures.sh`.

### 1. Rust core module unit tests (offline, no chain, no keys)

`modules/lez_bridge/rust-lib/Cargo.toml` has a path dependency on `../logos-rust-sdk-src`. Stage the SDK once from `logos-module-builder`, then run `cargo test`:

```sh
# From the repository root (replace <rev> with the revision in modules/lez_bridge/flake.lock):
nix build github:logos-co/logos-module-builder/<rev>#rust-sdk-src -o modules/lez_bridge/logos-rust-sdk-src
cd modules/lez_bridge/rust-lib
cargo test
```

All unit tests run offline using in-process stand-ins (`wallet::stand_in`, `tests::Replay`, `tests_r9::MultiProviderTransport`, and stand-in LEZ RPCs):

| Test module | What it verifies |
| :--- | :--- |
| `tests.rs` | C++ keyword guard on `LezBridgeModule`, registry, deposit plans/requests, CLI claims, holdings, redemptions, admin, error codes. |
| `tests_names.rs` | Names Wallet mode gates, `app_secret` derivation, private claims/burns, `recover()`, wallet busy/timeout handling. |
| `tests_relayed.rs` | Golden relayed-claim vector (`testdata/relayed-claim-v1.json`), claim-file validation, dry run, `relayed_claim_build`/`submit`, nonce resync, ambiguous relay recovery. |
| `tests_sendback.rs` | Full send-back lifecycle from `logoswd1…` code to `logosrel1…` release code, `send_back_settle`, local prover stdin secret handling, reverted burns, rate limits. |
| `tests_bridges.rs` | `logosbr1…` bridge codes (`bridges`, `bridge_check`, `bridge_add`, `bridge_use`, `bridge_remove`) and per-item deployment isolation. |
| `tests_scaffold.rs` | `scaffold_patch.rs` `try_lock` patching at all 3 sites, `scaffold_busy` answers, `build_info`. |
| `tests_v8.rs` | Native attested private claim builder (without CLI), light-client anchor reads, `L1SigGate` committee gate views. |
| `tests_r6.rs` | RFP-022 R6 RPC failure recovery: timeouts, 429, 5xx, garbage, pruned/short replies, extended outages, plain backoff wording, LEZ block cache worker, `eth_rpc_module` outages. |
| `tests_r7.rs` | RFP-022 R7 interrupted user operations: corrupt/unreadable store fail-closed guards and crash/restart no-double-send markers across every flow. |
| `tests_r9.rs` | RFP-022 R9 Sepolia RPC failover, per-provider span isolation, short-read fallback, and public/private claim relay outage recovery. |
| `tests_u5.rs` | Random claim and release privacy delays (`1 h–48 h` / `1 s–24 h`), `claim_early` overrides, zero secret/delay leakage. |
| `tests_devdoc.rs` | Checks this document: every `LezBridgeModule` trait method is documented, every documented call exists in the trait, and every JSON block parses. |

### 2. Mini-app JavaScript logic tests

If you reuse the QML unwrapping, privacy, or error-title patterns from `modules/lez_bridge_ui/qml/logic.mjs`, run its test suite with Node.js:

```sh
node modules/lez_bridge_ui/logic.test.mjs
```

### 3. Fixture mode (UI development without a chain or wallet)

`modules/fixtures/v2-demo/` holds recorded JSON replies for every flow (registry, deposits, claim plans, proving jobs, relayed claims, redemptions, exits, recovery, settings, `eth_module_status`, and admin).

Enable fixture mode in either of two ways:

- Set the environment variable before starting Basecamp: `LEZ_BRIDGE_FIXTURES=/abs/path/to/repo/modules/fixtures/v2-demo`
- Or call `set_fixtures("/abs/path/to/repo/modules/fixtures/v2-demo")` at runtime (persisted in `<data>/fixtures.json`; pass `""` to turn off).

In fixture mode, every non-settings call returns `<dir>/<method>.json` with `"fixture": true` added. To re-record fixtures against a local v2 demo checkout, see `modules/tools/record-fixtures.sh` (`cargo test record_v2_fixtures -- --ignored --nocapture`).

### 4. Packaging `.lgx` and testing over real Logos Core IPC

Build portable `.lgx` packages (stamps `config().build` with commit and UTC timestamp):

```sh
# Core module only:
modules/build-lgx.sh /tmp/lez-bridge-out module

# Both core module and reference QML mini-app:
modules/build-lgx.sh /tmp/lez-bridge-out both
```

To smoke-test the built `.lgx` over real Logos Core IPC in an isolated `logosctl` session (read-only and dry-run calls only), inspect and adapt `modules/tests/logosctl-e2e.sh <lgx-dir>`.

### 5. Headless Basecamp journeys (`modules/journeys/`)

`modules/journeys/` contains 13 headless Basecamp 0.4.2 journeys (`00-open.journey` through `12-eth-module.journey`) covering opening the app, overview, registry, deposit planning, claim-file checks, redemptions, holdings/exits/recovery, settings, admin, layout, stored deposits (`seeds/r2-positions.json`), LEZ block cache seeding (`seeds/r7-v5-lez-blocks.json`), and `eth_rpc_module`.

Journeys only read, plan, and check — they never sign, deposit, claim, or burn. Seed files under `modules/journeys/seeds/` contain public chain data only (all `"secret"` fields are empty).

To run a journey in your own checkout with Basecamp's headless kit (`journey.mjs`):

1. Build the `.lgx` packages with `modules/build-lgx.sh <out-dir> both`. For a release put the proof helper in the module's package with `modules/lez_bridge/add-helper.sh <lez_bridge.lgx> <release-prover folder> <out.lgx>`, then sign it: Basecamp doesn't start a module whose folder differs from its package, so the helper can't be added after installing.
2. Create an isolated Basecamp profile directory and install the built `lez_bridge` and `lez_bridge_ui` `.lgx` packages into it.
3. For journeys with a `# seed-positions:` or `# seed-lez-blocks:` header, copy the named seed file from `modules/journeys/seeds/` into `<isolated-home>/.config/logos-lez-bridge/positions.json` or `<isolated-home>/.config/logos-lez-bridge/lez-blocks/<cache-file>`.
4. Run Basecamp's headless kit `journey.mjs` against the isolated profile for the `.journey` file you want to test (see the header of `journey.mjs` in the Basecamp headless kit and `modules/journeys/README.md`).
