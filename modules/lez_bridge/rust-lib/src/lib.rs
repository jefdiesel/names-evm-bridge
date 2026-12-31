//! LEZ bridge core module (RFP-022 Usability #1): the private Ethereum <-> LEZ bridge for any
//! Logos app. The trait below is the module's contract; the builder derives the `.lidl` from it.
//!
//! Every method returns JSON text:
//!
//! ```json
//! { "success": true,  "value": <answer>, "error": null }
//! { "success": false, "value": null,     "error": "why, in words a person can act on" }
//! ```
//!
//! Every parameter is a `String` (amounts are decimal text: values reach 1e18 and more, which
//! JavaScript numbers can't hold). No method or parameter name is a C++ keyword (the code
//! generator does not escape them; a test checks).
//!
//! What runs where:
//! - This module reads and shapes: settings, the registry (the Ethereum vault and the LEZ
//!   bridge), deposit plans and requests, positions, privacy reports.
//! - **Names Wallet mode** (`config().wallet == "names"`, the default): the person's accounts
//!   and keys are in the Names Wallet (`wallet.rs`). Deposit and exit secrets come from its
//!   `app_secret` (asked by this module, so they are `lez_bridge`'s values); claims and burns are
//!   built by the CLI (`--emit-call`, nothing sent) and proposed to the wallet as private calls,
//!   which the person approves in the Names app and the wallet proves. This module never proves.
//! - **CLI wallet mode** (`cli`, developer setups): everything that touches a wallet or proves
//!   runs in the `lez-bridge` CLI, started by this module as a background job (`jobs.rs`)
//!   through one adapter (`cli.rs`, CLI-CONTRACT.md). Sends are dry runs in this build.
//!
//! Fixture mode (`LEZ_BRIDGE_FIXTURES=<dir>` or `set_fixtures`): every method but the settings
//! answers the reply recorded in `<dir>/<method>.json`, so the mini-app can be built and
//! rendered without a chain. The recorded replies come from this module against the real v2
//! demo (`modules/fixtures/`).

mod address_book;
mod admin_eth;
mod arrival;
mod attested;
mod bridge_code;
mod bridges;
mod claim_plan;
mod cli;
mod compare;
mod config;
mod delay;
mod eth;
mod guard;
mod jobs;
mod lez;
mod lez_blocks;
mod names_mode;
mod plan;
mod privacy;
mod qr;
mod receive;
mod relay_private;
mod relayed;
mod remove;
mod request;
mod retry;
mod sendback;
mod store;
mod takeback;
mod text;
mod util;
mod vault;
mod wallet;
mod withdraw;

use config::{Config, Deployment};
use eth::{EthSource, JsonRpc, LogosEthModule};
use jobs::{Jobs, Spec};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::collections::BTreeSet;
use store::{public_view, Store};
use util::{format_amount, hex0x, now_ms, units};

/// The calls this build answers beyond the original set (`config().features`).
/// `account_add`: asks the Names Wallet to add an account to this app's access when the wallet
/// lists `grant_add_account` (wallet::add_account).
/// `receive_deployment`: `receives`/`receive_status` read each deposit on the deployment it was made
/// on and name it (`deployment: {id, label, current, network}`).
/// `send_back`: the `send_back_*` calls (`modules/NAMES-SEND-BACK.md`).
/// `bridges`: bridge deployments as data: `bridges`, `bridge_code`, `bridge_check`, `bridge_add`,
/// `bridge_use`, `bridge_remove` (`bridges.rs`, NAMES-SEND-BACK.md §9); every stored item keeps its own.
/// `send_back_address`: `send_back_check` / `send_back_plan` also take a plain EIP-55 Ethereum address.
/// `send_back_recipients`: the Ethereum addresses sent back to before (`send_back_recipients`, `send_back_forget`).
/// `account_history`: `send_back_check` of a pasted address carries `history` (transactions sent, balance).
pub const FEATURES: [&str; 30] = [
    "relayed_claim", "relayed_claim_check_with", "relayed_claim_build", "relayed_claim_submit", "account_hint",
    "receive", "deposit_code", "public_receive", "receive_status", "receives", "relayed_claim_check_deposit", "account_add", "build_id",
    "receive_request", "receive_deployment", "send_back", "send_back_settle", "bridges", "send_back_address", "send_back_recipients", "account_history",
    "admin_eth_plan", "admin_eth_pending", "eth_module_status", "recover_exits",
    // The Names app's address book, its Remove, the claim time and the release-fee choice.
    "address_book", "receive_remove", "send_back_remove", "claim_delay", "release_fee_choice",
];

pub const MODULE_VERSION: &str = "0.2.8";

/// A stored deposit with no deployment kept (a build from before 2026-11-15 kept none): what is
/// said instead of guessing which vault to read it on.
pub(crate) const NO_DEPLOYMENT_TEXT: &str = "This deposit was stored by an older build of this app, which didn't record which bridge it is on, so its status can't be read without guessing. Nothing was read. Recover finds it again and records its bridge: run Recover with the bridge it was made on chosen (bridge v3 for a deposit made before 15 November 2026, when v4 became the default).";

pub trait LezBridgeModule: Send + 'static {
    // ── Settings ────────────────────────────────────────────────────────

    /// The settings and what is ready: `{module_version, sequencer, eth_rpc, eth_proof_rpc,
    /// eth_source, deployment, cli, wallet_dir, proving, fixtures, ready: {cli, wallet, why}}`.
    fn config(&mut self) -> String;

    /// The Ethereum JSON-RPC used for chain `chain_id` (decimal text), e.g. `11155111`.
    fn set_eth_rpc(&mut self, chain_id: String, url: String) -> String;

    /// The Ethereum JSON-RPC that serves `eth_getProof` well behind the head (for claims).
    fn set_eth_proof_rpc(&mut self, chain_id: String, url: String) -> String;

    /// Where Ethereum reads come from: `rpc`, or `logos_module` (Basecamp's `eth_rpc_module`).
    fn set_eth_source(&mut self, source: String) -> String;

    /// Read-only status of Basecamp's `eth_rpc_module` for the active chain: loaded or not, chain
    /// configured, verified proxy on or off, and the head block it reads.
    fn eth_module_status(&mut self) -> String;

    /// The LEZ sequencer (http/https). Loopback only while the CLI refuses anything else.
    fn set_sequencer(&mut self, url: String) -> String;

    /// The `lez-bridge` program and the wallet folder it uses (its `LEE_WALLET_HOME_DIR`).
    fn set_cli(&mut self, program: String, wallet_dir: String) -> String;

    /// The bridge deployment: a built-in name (`sepolia-demo-v2`), a path to a deployment JSON
    /// file, or the JSON itself.
    fn use_deployment(&mut self, source: String) -> String;

    /// Serve recorded replies from folder `dir` ("" turns fixture mode off).
    fn set_fixtures(&mut self, dir: String) -> String;

    // ── Bridge deployments (bridges.rs, NAMES-SEND-BACK.md §9) ──────────

    /// The bridge new receives and send-backs use, and the list to choose from (built in and
    /// added): `{active, active_row, list: [{id, label, kind, current, vault, vault_short, words,
    /// words_text, has_code, release_note, endpoint_host, items, removable}], warning}`. No chain read.
    fn bridges(&mut self) -> String;

    /// A listed bridge's code (`logosbr1…`) and its four words; `id` "" for the chosen one.
    fn bridge_code(&mut self, id: String) -> String;

    /// Reads a pasted bridge code and checks it on Sepolia (this module's own RPCs) and on its LEZ
    /// endpoint: `{ok, id, builtin, added, label, vault, vault_short, endpoint_host, words,
    /// words_text, checks: [{key, ok, text}], error: {code, message}, warning}`. Stores nothing.
    fn bridge_check(&mut self, code: String) -> String;

    /// Checks the code again on both chains and keeps it (mode 600); `{"use": true}` also chooses
    /// it for new receives and send-backs. A refused code answers `{ok: false, error}`.
    fn bridge_add(&mut self, code: String, options_json: String) -> String;

    /// Chooses the bridge (a built-in or added id) that NEW receives and send-backs use. A stored
    /// deposit, send-back or claim keeps the bridge it was made on.
    fn bridge_use(&mut self, id: String) -> String;

    /// Forgets an added bridge, when it isn't the chosen one and nothing on this computer names it.
    fn bridge_remove(&mut self, id: String) -> String;

    /// The Ethereum addresses `account` sent back to before on this bridge's chain, newest first
    /// (`""`: every account's): `{recipients: [{account, chain_id, address, short, last_used}]}`.
    /// Kept when a burn is signed and handed to the relay. No chain read.
    fn send_back_recipients(&mut self, account: String) -> String;

    /// Forgets a remembered Ethereum address (`account` "": for every account).
    fn send_back_forget(&mut self, account: String, address: String) -> String;

    // ── What the Names app and earlier versions also call (testdata/kept-calls.json) ──

    /// The saved Ethereum withdraw addresses (a short local nickname each; never on chain) and the
    /// addresses sent back to before that have no name: `{addresses: [{address, short, nickname,
    /// words, words_text, last_used, saved_at, saved}], deployment, chain_id, vault, max}`. The words
    /// are the bridge new send-backs use now. No chain read.
    fn address_book_list(&mut self) -> String;

    /// Saves `address` (EIP-55) under `nickname` (1 to 24 of `[A-Za-z0-9 ._-]`), or renames it:
    /// `{ok: true, entry, addresses}` or `{ok: false, error: {code, message}}`. Local only.
    fn address_book_save(&mut self, address: String, nickname: String) -> String;

    /// Drops a saved address and forgets it from the addresses sent to before (every account):
    /// `{ok: true, removed, addresses}`. Local only.
    fn address_book_remove(&mut self, address: String) -> String;

    /// Removes receive `id` only when that can't lose money, checked now on its own deployment: no
    /// deposit for its commitment on Sepolia, or claimed on LEZ. `{removed, id, code, text,
    /// checked}` (always a success); a removed receive is kept as a tombstone, one removed with no
    /// deposit comes back when a deposit to its code appears, and its key index is never handed out again.
    fn receive_remove(&mut self, id: String) -> String;

    /// Removes send-back `id` only when no burn of its exit exists or can still appear, or its
    /// release is done, checked now (Sepolia, the Names Wallet once, the LEZ blocks up to the tip):
    /// `{removed, id, code, text, checked}` (always a success); its exit index is never reused.
    fn send_back_remove(&mut self, id: String) -> String;

    /// A private receive's claim time as the Names app's claim page reads it: `{id, delay: "on" | "off" |
    /// "pending", why, text, now, due, claim_at, planned_claim_at, chose_now_at, min_s, max_s}` (Unix
    /// seconds). Drawn once per deposit. `{"now": true}` records the choice to claim early,
    /// `{"now": false}` takes it back. No chain read, no wallet call.
    fn receive_claim_plan(&mut self, id: String, options_json: String) -> String;

    /// The release-relay fee choices for one amount on the Bridge to Ethereum step (feature
    /// `release_fee_choice`): `{symbol, denom_text, choices: [{choice, fee, fee_text, pct, receive_text,
    /// title, text, default}], who, privacy}`. Choice 0 (the default) is no relay fee: the person
    /// finishes the release or the settlement service does. No wallet call; nothing stored.
    fn send_back_fee_menu(&mut self, token: String, denom_index: String) -> String;

    /// `send_back_plan` with options: `{"relay_fee_choice": n}` caps the release-relay fee inside the
    /// exit at the vault's menu value n (0 = none). A pasted address takes any choice; a withdraw-to
    /// code only its own (another is refused: the four words are made with it).
    fn send_back_plan_with(&mut self, token: String, denom_index: String, account: String, code: String, options_json: String) -> String;

    /// Kept for older callers, always refused: this version never writes an exit's secret to a file, so
    /// there is no proof command to run by hand (`send_back_prove` runs the helper).
    fn send_back_witness(&mut self, id: String) -> String;

    /// `send_back_prove(id)`; refused with a `relayer` or a `relay_fee` (no paid relayer in this version).
    fn send_back_prove_with(&mut self, id: String, options_json: String) -> String;

    /// Kept for older callers: `{available: false, reason}`. This version has no paid release relayer.
    fn release_relayer_info(&mut self, url: String) -> String;

    /// Kept for older callers, always refused (`release_relayer_info`).
    fn release_relayer_hand(&mut self, id: String, url: String) -> String;

    /// Kept for older callers, always refused (`release_relayer_info`). It never starts a program.
    fn release_relayer_daemon(&mut self, action: String, options_json: String) -> String;

    // ── Reading the bridge ──────────────────────────────────────────────

    /// The registry on both sides: tokens with denominations, fees, the relay-fee menu, caps
    /// and current usage, cap weights, freeze state on Ethereum and LEZ, the release delay,
    /// the LEZ float and sponsor amount, and the attestation instance (latest anchor and age).
    fn registry(&mut self) -> String;

    /// `registry()`, read again now: for a button the person pressed. (An answer under 2 s old
    /// is still reused, so hammering the button doesn't hammer the nodes.)
    fn registry_refresh(&mut self) -> String;

    /// A split of `amount` (human text, e.g. `1,250.5`) of `token` (symbol or address) into the
    /// vault's denominations, a staggered sending schedule, fees and a privacy report.
    fn plan_deposit(&mut self, token: String, amount: String) -> String;

    // ── Deposits and claims ─────────────────────────────────────────────

    /// A deposit request for one denomination (`denom_index`) to LEZ account `account`: the
    /// commitment, the vault call (and the ERC-20 approval), an EIP-681 link and its QR, and an
    /// export text. A fresh secret is kept on this computer only.
    fn make_deposit_request(&mut self, token: String, denom_index: String, account: String) -> String;

    /// The same for a PUBLIC LEZ account, which `make_deposit_request` refuses: claiming into a
    /// public account publishes the deposit's secret and links the two sides for good, so this
    /// needs `confirm_weaker` = "true". With the Names Wallet: a public account given to this app
    /// (`Public/<id>`), its secret from `app_secret` of that account; the reply adds `not_private`
    /// (the notice to show before the person deposits). Its claim is the relayed public claim.
    fn make_public_deposit_request(&mut self, token: String, denom_index: String, account: String, confirm_weaker: String) -> String;

    /// Adds a deposit made elsewhere: `{secret, account, token, denom_index}`. Until the CLI
    /// derives secrets from the seed, this is how a deposit from another install is claimed.
    fn import_deposit(&mut self, deposit_json: String) -> String;

    /// This computer's deposits, each with its stage and timeline (sent → finalized → anchor
    /// recorded → suggested claim time → claimed) and its anonymity set.
    fn deposits(&mut self) -> String;

    /// The claim of deposit `id`, checked by a dry run (nothing proven or sent): one-time
    /// recipient, sponsorship, fee, the local diagnosis if it would be refused, proving cost.
    fn claim_plan(&mut self, id: String) -> String;

    /// Starts the claim of deposit `id` as a job: `options_json` `{reveal_recipient,
    /// claim_early, confirm_weaker, dry_run}`. Any choice that weakens privacy needs
    /// `confirm_weaker: true`. Returns the job.
    fn claim(&mut self, id: String, options_json: String) -> String;

    // ── Jobs ────────────────────────────────────────────────────────────

    /// Every job, newest first.
    fn jobs(&mut self) -> String;
    /// One job: `{id, kind, state, phase, phases, elapsed_s, prove_estimate_s, peak_rss_mb,
    /// log_tail, result, error, can_pause, can_resume, can_cancel}`.
    fn job(&mut self, id: String) -> String;
    fn pause_job(&mut self, id: String) -> String;
    fn resume_job(&mut self, id: String) -> String;
    fn cancel_job(&mut self, id: String) -> String;

    // ── Holdings, redemption, exits ─────────────────────────────────────

    /// The wrapped tokens this wallet holds, per account (private first), from a cache the
    /// module refreshes in the background (`as_of`, `stale`, `refreshing`).
    fn holdings(&mut self) -> String;

    /// The wallet's accounts and their kind, to choose a claim target (private pre-selected).
    fn accounts(&mut self) -> String;

    /// Status of this deployment's LEZ bridge-blocks cache (`{state: "reading"|"done"|"error",
    /// progress: {scanned, total, next_block, target_block, message}, error}`). Reads the tip and
    /// starts the background reader when more than 500 blocks behind; answers from shared state
    /// while the worker runs.
    fn lez_blocks_status(&mut self) -> String;

    /// A redemption plan: `amount` of `token` to Ethereum address `eth_to`, relay fee choice
    /// `relay_fee_index` ("0" none, "1".. the menu), split into burns, with warnings about
    /// the recipient and what the vault can release.
    fn plan_redeem(&mut self, token: String, amount: String, eth_to: String, relay_fee_index: String) -> String;

    /// Starts the burns of plan `plan_id` as a job (`options_json` as for `claim`).
    fn redeem(&mut self, plan_id: String, options_json: String) -> String;

    /// Burns this computer made, and what each waits for on Ethereum.
    fn exits(&mut self) -> String;

    /// Whether a deposit that never arrived can be taken back on Ethereum: only after the bridge was shut down for good.
    /// `file`: the deposit page's claim file, or the file `lez-bridge deposit-secret` wrote (a path or its text).
    fn take_back_check(&mut self, file: String) -> String;
    /// Starts the proof that takes it back: `options_json` `{recipient, state_file}`.
    fn take_back_prove(&mut self, file: String, options_json: String) -> String;
    /// The take-backs on this computer.
    fn take_backs(&mut self) -> String;
    /// The proof's short form, checked by the vault's verifier; answers the transaction to send.
    fn take_back_seal(&mut self, id: String, seal: String) -> String;

    /// Releasing an exit on Ethereum. Not possible yet: the outbound proof (G2) is not built.
    /// Answers that plainly, with what is missing.
    fn release(&mut self, exit_id: String, relayer_json: String) -> String;

    /// Takes a burned piece of a private withdrawal (`exits()` id) to its payout: from then on it is
    /// followed like a send-back. Answers that view (`send_back_status`'s, with `settle_offer`) and its
    /// `id`, which `send_back_status`, `send_back_prove` and `send_back_settle` take. Names Wallet mode.
    fn exit_follow(&mut self, exit_id: String) -> String;

    /// The person has read that exit `exit_id` arrived: `exits()` then says `arrival_new: false` for good.
    fn arrival_seen(&mut self, exit_id: String) -> String;

    /// Finds this account's positions again (`gap_limit` deposits past the last one found).
    fn recover(&mut self, account: String, gap_limit: String) -> String;

    /// Finds unredeemed burns of `account` in Names Wallet mode from the wallet's `RFP022/exit`
    /// values and `eth_dests` (JSON array of 1–8 Ethereum withdrawal addresses), scanning Ethereum
    /// exit leaves and LEZ bridge blocks across gap rounds of 64.
    fn recover_exits(&mut self, account: String, eth_dests: String, gap_limit: String) -> String;

    /// What is public and what each chosen override leaks: `choices_json` `{flow, <override>:
    /// true, anonymity_set}` (see privacy.rs). An empty choice is the private default.
    fn privacy_report(&mut self, choices_json: String) -> String;

    // ── Admin ───────────────────────────────────────────────────────────

    /// Roles on both sides, whether this wallet holds the LEZ admin or freezer key, the state an
    /// admin manages, and which operations this build offers.
    fn admin_status(&mut self) -> String;

    /// One admin operation: `{op, ...}` with op `freeze`, `unfreeze` (`mint`, `burn`, `token`),
    /// `set_sponsor` (`amount`), `fund_float` (`amount`, `from`), `register_token`
    /// (`eth_token`, `definition`, `decimals`, `denoms`), or an Ethereum-side `eth_*` op, which
    /// delegates to `admin_eth_plan` and returns transaction steps for the person's Ethereum wallet.
    fn admin_action(&mut self, action_json: String) -> String;

    /// Plans an Ethereum vault admin transaction (`{op, …}`): builds `{step, to, value, data, text}`
    /// steps for the person's own Ethereum wallet (never signs or sends). Decides instant vs.
    /// timelocked (`schedule` + later `execute`) via `eth_call` against the vault.
    fn admin_eth_plan(&mut self, action_json: String) -> String;

    /// Lists scheduled, ready, expired, executed, and cancelled vault timelock actions from the
    /// vault's event logs since the deployment's start block, re-checking `scheduledEta(id)` for
    /// waiting and ready entries and providing `execute` / `cancel` steps.
    fn admin_eth_pending(&mut self) -> String;

    // ── The Names Wallet ────────────────────────────────────────────────

    /// Where the accounts are and what the Names Wallet has granted: `{mode, connected,
    /// accounts: [{account, kind}], token_source: {accepted, request}, needs}`. In `names` mode,
    /// once connected, this also proposes the bridged tokens as a token source (first run).
    fn wallet_status(&mut self) -> String;

    /// Asks the Names Wallet for access (`request_access`): the request to watch.
    fn wallet_connect(&mut self) -> String;

    /// How a Names Wallet request this module made stands (`request_status`, in general terms).
    /// Used by the 2.5 s timer poll: respects an active unreachable cooldown without clearing it.
    fn wallet_request(&mut self, request_id: String) -> String;

    /// Manual "Check now" for a Names Wallet request: clears any remembered unreachable cooldown
    /// first, then asks `request_status` once.
    fn wallet_request_now(&mut self, request_id: String) -> String;

    /// `names` (the Names Wallet) or `cli` (the lez-bridge CLI's own wallet folder).
    fn set_wallet_mode(&mut self, mode: String) -> String;

    // ── Claim a deposit into a public account (Names Wallet, relayed) ────
    // The wallet signs the claim; the bridge's relay sends it and pays the fee (relayed.rs).

    /// Checks a claim file the deposit page saved, given as its JSON text or as a file path
    /// (`file://…` too), and everything a relayed claim needs, reading only: the bridge on LEZ,
    /// the deposit's leaf on Sepolia (final), a recorded root, the nullifier unspent, the
    /// relay's payer and caps. Builds the call the wallet will sign. Nothing is proposed,
    /// signed or sent (the dry run). `{ok, id, deposit, network, relay, call, checks, wallet,
    /// privacy, wording, error: {code, message}}`; the claim key stays in memory under `id`.
    fn relayed_claim_check(&mut self, claim: String) -> String;

    /// `relayed_claim_check` with options (`options_json`): `{"wallet_hint": false}` skips the
    /// reply's `wallet` part (`{"skipped": true, "needs": null}`), so the check asks the Names
    /// Wallet nothing and never waits on it: for a caller that is the wallet (the Names app).
    /// `{}` is the same as `relayed_claim_check`. A separate method because a generated method
    /// takes a fixed number of arguments.
    fn relayed_claim_check_with(&mut self, claim: String, options_json: String) -> String;

    /// Proposes the checked claim `check_id` to the Names Wallet (`propose_relayed_call`), after
    /// its gates (connected, the account given to this app, the programs declared, LEZ 0.4):
    /// `{needs, request, message}` while the person has something to approve, else the job.
    /// Safe to call again after a timeout: a claim that has a running job gets that job back, and
    /// after a proposal that got no answer it answers `{needs: "uncertain", uncertain, message}`
    /// until `options_json` is `{"after_uncertain": true}` (the person looked in the Names app) or
    /// 11 minutes passed. A busy wallet is asked again (2, 4, 6, 8 s; 30 s at most).
    fn relayed_claim(&mut self, check_id: String, options_json: String) -> String;

    /// "Receive from Ethereum": where stored deposit `id` stands, for a 60 s poll: `{stage:
    /// requested|deposited|final|claimable|claimed, text, leaf, block, tx, confirmations,
    /// final_in_min, claimed_block, claim: relayed|private, reads: {sepolia, lez}}`. Claimable is
    /// a root the bridge recorded on LEZ (as the relayed check), claimed is the deposit's
    /// nullifier account; no wallet call. Sepolia logs are read again only when the vault's count
    /// moved.
    fn receive_status(&mut self, id: String) -> String;

    /// `relayed_claim_check` for stored deposit `id` (a public account's, made by the Names
    /// Wallet): its claim key from `app_secret` instead of a claim file. Same reply and `id`;
    /// `{needs: "secret", …}` while the person approves this app's values first. `options_json`
    /// as `relayed_claim_check_with` (`{"wallet_hint": false}`).
    fn relayed_claim_check_deposit(&mut self, id: String, options_json: String) -> String;

    /// This install's "Receive from Ethereum" deposits (made by the Names Wallet's secret, or
    /// found by `recover`), newest first: `{receives: [{id, symbol, denom, denom_text, decimals,
    /// amount_text, account, account_kind, commitment, created, key_index, claim, claimed, stage,
    /// text, leaf, block, tx, claimed_block, as_of}]}` with the stage `receive_status` last saw
    /// (`unknown` before its first call). No chain or wallet read.
    fn receives(&mut self) -> String;

    /// The deposit code of stored deposit `id` again (a receive made in an earlier session):
    /// `{id, request, link, request_url, request_qr, compare: {first, last, text, words,
    /// words_text}, commitment, symbol, denom, denom_text, amount_text, chain_id, vault, deployment,
    /// network, account, account_kind, claimed, stage, text, as_of}` with the stage `receive_status`
    /// last saw. Rebuilt from the stored deposit, the same bytes as the first reply; no wallet call,
    /// no secret, no chain read. Refused for an unknown id, or a deposit whose stored data can't
    /// rebuild its code (made by a build that kept no vault).
    fn receive_request(&mut self, id: String) -> String;

    /// For a host that signs the claim itself (the Names app, `modules/NAMES-EMBED.md` Part B): the
    /// call for checked claim `check_id`, exactly `propose_relayed_call`'s input: `{check, account,
    /// call: {program, message, accounts, fee: {payer, gas_limit, tip, max_fee}, privacy}, summary,
    /// network, deployment, bridge_program, token_program, watch, wording, privacy}`. Asks no
    /// wallet, sends nothing. The message carries the claim key (the claim reveals it).
    fn relayed_claim_build(&mut self, check_id: String) -> String;

    /// For that host: its half-signed `transaction` (hex) of checked claim `check_id`. Starts the
    /// claim job at the relay phase (or gives a job that says `needs: "sign_again"` its new
    /// signature); then `relayed_claim_status`. Returns the job.
    fn relayed_claim_submit(&mut self, check_id: String, transaction: String) -> String;

    /// Claim job `job_id`, moved on as far as it can go now: approved in the wallet, handed to
    /// the relay, in a block. `{id, state, phase, phases, note, tx, block, result, error}`.
    fn relayed_claim_status(&mut self, job_id: String) -> String;

    /// Every relayed claim job, newest first.
    fn relayed_claims(&mut self) -> String;

    /// Cancels claim job `job_id` while it waits for the person's approval.
    fn relayed_claim_cancel(&mut self, job_id: String) -> String;

    /// Forgets checked claim `check_id` (its claim key leaves memory).
    fn relayed_claim_forget(&mut self, check_id: String) -> String;

    // ── Send back to Ethereum (modules/NAMES-SEND-BACK.md) ─────────────
    // Public accounts, a `release == "proof"` deployment (v4). No reply carries the exit secret.

    /// The bridge page link the wallet copies (`#withdraw`), and whether this bridge can send back.
    fn send_back_link(&mut self) -> String;

    /// What a `logoswd1…` withdraw-to code says: `{ok, recipient, words, words_text, fee_choice,
    /// warnings}` or `{ok: false, error: {code, message}}`. No wallet call.
    fn send_back_check(&mut self, code: String) -> String;

    /// Derives the exit secret through the wallet (`needs: "secret"` the first time), stores the
    /// exit (no secret) and answers its view: `{id, stage, amount_text, receive_text, recipient,
    /// words_text, exit_commitment, …}`.
    fn send_back_plan(&mut self, token: String, denom_index: String, account: String, code: String) -> String;

    /// The burn as the relayed call the Names Wallet signs (`propose_relayed_call`'s input). Pure
    /// apart from the relay's caps; holds `E`, never the exit secret.
    fn send_back_build(&mut self, id: String) -> String;

    /// Proposes the burn to the Names Wallet (`needs: "names_update"` while the wallet can't sign one).
    fn send_back_burn(&mut self, id: String, options_json: String) -> String;

    /// A burn the Names app signed (hex), handed to the bridge's relay (`bridge_relayBurn`).
    fn send_back_submit(&mut self, id: String, transaction: String) -> String;

    /// Every send-back of this computer, newest first (no chain read).
    fn send_backs(&mut self) -> String;

    /// Moves send-back `id` on as the chains say: `{stage, text, wait, burn_block, leaf_index,
    /// root, releasable_at, released_tx, reads}`. For a 60 s poll.
    fn send_back_status(&mut self, id: String) -> String;

    /// Starts the release prover (set with `set_release_prover`) as a job; `needs: "prover"` without one.
    fn send_back_prove(&mut self, id: String) -> String;

    /// Attaches the Groth16 seal (hex) once Sepolia's verifier accepts it for this send-back (a read).
    fn send_back_seal(&mut self, id: String, seal: String) -> String;

    /// Hands the proof made on this computer for send-back `id` to the payout service (`bridge_settle`),
    /// which wraps and releases it; `send_back_status` follows it. Only the proof and its public journal
    /// go; without that proof nothing is sent (`needs: "prover"`). No option sends the exit secret.
    fn send_back_settle(&mut self, id: String, options_json: String) -> String;

    /// The `logosrel1…` release code and its link, once the seal is in.
    fn send_back_release_code(&mut self, id: String) -> String;

    /// The release prover's command, a JSON array of strings (the helper and any wrapper in
    /// front of it); `[]` turns it off.
    fn set_release_prover(&mut self, argv_json: String) -> String;

    /// The payout service's own address (http or https), apart from the LEZ endpoint; empty: the bridge's.
    fn set_payout_service(&mut self, url: String) -> String;

    /// Called once the module is wired to the host.
    fn on_context_ready(&mut self, _ctx: &RustModuleContext) {}
}

// The builder injects the generated scaffold here: `install`, `RustModuleContext`, `context()`
// and `modules()`. Unit tests build without it. It is the builder's generated/provider_gen.rs with
// its instance lock taken by try_lock (build.rs, scaffold_patch.rs).
#[cfg(not(test))]
include!(concat!(env!("OUT_DIR"), "/provider_gen.rs"));

/// How many places the built scaffold takes its instance lock with try_lock (build.rs): 3 in a
/// module build, "none" in unit tests. Kept whole in the library, so a built file can be checked
/// with `grep -a lez-bridge-scaffold-try-lock=`; `config()` says it too.
pub const SCAFFOLD_LINE: &str = concat!("lez-bridge-scaffold-try-lock=", env!("LEZ_BRIDGE_SCAFFOLD_TRY_LOCK_SITES"));

/// The source commit this module was built from and when (build.rs: `build-id.txt`, written by
/// `modules/build-lgx.sh`, or `v<version>` / `"release"` in a pure Nix release build; `"unknown"`
/// in unit tests). Kept whole in the library so a built file can be checked with
/// `grep -a lez-bridge-build-commit=`.
pub const BUILD_COMMIT_LINE: &str = concat!("lez-bridge-build-commit=", env!("LEZ_BRIDGE_BUILD_COMMIT"));
pub const BUILD_DATE: &str = env!("LEZ_BRIDGE_BUILD_DATE");

/// `config().build`: tells one module build from another (`modules/AGENTS.md`).
pub fn build_info() -> Value {
    json!({ "commit": BUILD_COMMIT_LINE.trim_start_matches("lez-bridge-build-commit="), "built": BUILD_DATE, "version": MODULE_VERSION })
}

/// What the generated dispatch answers when the module's one lock is held: a call that came in
/// through the nested event loop of a call waiting on another module (the names module). Before
/// any module code runs; so "busy" always means "not taken, ask again" (scaffold_patch.rs).
pub(crate) mod scaffold_busy {
    use serde_json::{json, Value};

    pub const BUSY: &str = "The LEZ Bridge is busy with another call; nothing was done. Ask again in a moment.";
    pub const STOPPED: &str = "The LEZ Bridge module stopped after an internal error; unload it and load it again (or restart Basecamp) to use it again.";

    /// `{success: false, busy: true, value: null, error}` as JSON text, as every answer is (every
    /// method of this module returns text).
    pub fn answer(_method: &str) -> Value {
        Value::String(json!({ "success": false, "busy": true, "value": null, "error": BUSY }).to_string())
    }

    /// The lock was left poisoned by a call that panicked: refused, never taken over.
    pub fn stopped(_method: &str) -> Value {
        Value::String(json!({ "success": false, "value": null, "error": STOPPED }).to_string())
    }
}

#[cfg(test)]
pub struct RustModuleContext;

fn reply(outcome: Result<Value, String>) -> String {
    match outcome {
        Ok(value) => json!({ "success": true, "value": value, "error": null }),
        Err(error) => json!({ "success": false, "value": null, "error": error }),
    }
    .to_string()
}

/// Seconds after which a cached registry read is read again.
const REGISTRY_FRESH_MS: u64 = 30_000;
const GATE_STATE_FRESH_MS: u64 = 30_000;
const HOLDINGS_FRESH_MS: u64 = 60_000;
/// Fallback reason when a light-client bridge's attestation state cannot be read from LEZ.
pub(crate) const LIGHT_CLIENT_UNAVAILABLE: &str = "the light client could not be read";
/// Data folders whose holdings are being read now (one read per folder at a time).
// Fully qualified: the generated provider code (included below) imports `Mutex` itself.
static HOLDINGS_REFRESHING: std::sync::Mutex<BTreeSet<PathBuf>> = std::sync::Mutex::new(BTreeSet::new());

fn refreshing(dir: &Path) -> bool {
    HOLDINGS_REFRESHING.lock().is_ok_and(|s| s.contains(dir))
}

/// Marks `dir` as being read; false if it already was.
fn start_refresh(dir: &Path) -> bool {
    HOLDINGS_REFRESHING.lock().is_ok_and(|mut s| s.insert(dir.to_path_buf()))
}

fn end_refresh(dir: &Path) {
    if let Ok(mut s) = HOLDINGS_REFRESHING.lock() {
        s.remove(dir);
    }
}

pub(crate) enum VaultEvents {
    Done { events: Vec<eth::DepositEvent>, finalized: eth::BlockInfo, latest: u64 },
    Reading { progress: eth::ScanProgress, finalized: eth::BlockInfo },
}

pub(crate) enum ClaimMaterial {
    Ready {
        leaves: PathBuf,
        dir: PathBuf,
        root: String,
        anchor: String,
        anchor_number: u64,
        leaf_index: u64,
        eth_reads: u32,
    },
    Reading(eth::ScanProgress),
}

pub(crate) enum FetchMaterialError {
    ProofInvalid(String),
    Other(String),
}

impl FetchMaterialError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::ProofInvalid(m) | Self::Other(m) => m,
        }
    }
}

struct Bridge {
    data: PathBuf,
    cfg: Config,
    fixtures: Option<PathBuf>,
    registry_cache: Option<(u64, Value)>,
    /// Tests put a recorded Ethereum here.
    eth_override: Option<Box<dyn EthSource + Send>>,
    /// Checked claims (with their keys, in memory only) and signed transactions in flight.
    relayed: relayed::State,
}

impl Default for Bridge {
    fn default() -> Self {
        Bridge::open(config::data_dir())
    }
}

impl Bridge {
    /// The module on its data folder, as at every start.
    pub(crate) fn open(data: PathBuf) -> Self {
        let mut cfg = Config::load(&data);
        // A built-in bridge that was closed since it was chosen gives way to the one in use now: no screen offers a
        // switch. Its deposits and withdrawals stay stored under its name, and the settings file stays as it is.
        // One set up by hand stays, closed or not.
        if config::builtin(&cfg.deployment.name).is_some_and(|b| !b.closed.is_empty()) {
            cfg.deployment = config::default_deployment();
        }
        let fixtures = std::env::var_os("LEZ_BRIDGE_FIXTURES")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .or_else(|| util::read_json(&data.join("fixtures.json")).and_then(|v| v["dir"].as_str().map(PathBuf::from)));
        let b = Bridge { data, cfg, fixtures, registry_cache: None, eth_override: None, relayed: Default::default() };
        cli::sweep(&b.tmp_dir());
        b.runner().adopt();
        b
    }

    fn tmp_dir(&self) -> PathBuf {
        self.cfg.tmp_dir.clone().map(PathBuf::from).unwrap_or_else(|| self.data.join("tmp"))
    }

    fn runner(&self) -> Jobs {
        Jobs { dir: jobs::jobs_dir(&self.data) }
    }

    /// Starts a job, unless the balances read (which syncs and saves the wallet) is running:
    /// two processes saving one wallet would undo each other.
    fn start_job(&self, spec: Spec) -> Result<Value, String> {
        if refreshing(&self.data) {
            return Err("the wallet is catching up with the chain to read your balances; try again in a few seconds".to_owned());
        }
        self.runner().start(spec)
    }

    fn store(&self) -> Store {
        Store::at(&self.data)
    }

    fn save(&self) -> Result<(), String> {
        self.cfg.save(&self.data)
    }

    fn eth(&self) -> Result<Box<dyn EthSource + '_>, String> {
        self.eth_for(self.cfg.deployment.chain_id)
    }

    fn eth_module_transport(&self) -> std::sync::Arc<dyn eth::EthModuleTransport> {
        self.relayed
            .eth_module_transport
            .clone()
            .unwrap_or_else(eth::default_eth_module_transport)
    }

    fn clear_eth_proxy_cache(&self) {
        if let Ok(mut cache) = self.relayed.eth_proxy_cache.lock() {
            cache.clear();
        }
    }

    fn logos_eth_for(&self, chain_id: u64) -> LogosEthModule {
        let transport = self.eth_module_transport();
        let init = self.relayed.eth_module_init.clone();
        let epoch = init.epoch();
        let vp = if let Ok(cache) = self.relayed.eth_proxy_cache.lock() {
            cache.get(&chain_id).and_then(|&(e, st)| (e == epoch).then_some(st))
        } else {
            None
        };
        let vp = match vp {
            Some(state) => state,
            None => {
                let (state, cacheable) = eth::probe_verified_proxy_with_init(transport.as_ref(), &init, chain_id);
                if cacheable {
                    let cur_epoch = init.epoch();
                    if let Ok(mut cache) = self.relayed.eth_proxy_cache.lock() {
                        cache.insert(chain_id, (cur_epoch, state));
                    }
                }
                state
            }
        };
        LogosEthModule::with_state(chain_id, transport, vp, init)
    }

    /// Ethereum chain `chain_id` through this module's own RPC settings (never a URL from a code
    /// or a deposit): a stored item is read on its own deployment's chain.
    pub(crate) fn eth_for(&self, chain_id: u64) -> Result<Box<dyn EthSource + '_>, String> {
        if let Some(e) = &self.eth_override {
            return Ok(Box::new(Borrowed(e.as_ref())));
        }
        if self.cfg.eth_source == "logos_module" {
            return Ok(Box::new(self.logos_eth_for(chain_id)));
        }
        let url = self.cfg.rpc_for(chain_id).ok_or_else(|| format!("no Ethereum RPC is set for chain {chain_id}; set one in Settings"))?;
        Ok(Box::new(
            JsonRpc::new(url)
                .with_fallbacks(sepolia_fallbacks(chain_id, url))
                .with_provider_spans(self.relayed.log_reader.hard_caps_for_chain(chain_id)),
        ))
    }

    /// Ethereum proof RPC source for `eth_getProof` at historical blocks: stays on the Logos
    /// Ethereum module when chosen (no silent fallback), otherwise uses `proof_rpc_for` directly
    /// without falling back to pruned endpoints like PublicNode.
    pub(crate) fn proof_eth_for(&self, chain_id: u64) -> Result<(Box<dyn EthSource + '_>, String), String> {
        if let Some(e) = &self.eth_override {
            if self.cfg.eth_source == "logos_module" {
                return Ok((Box::new(Borrowed(e.as_ref())), e.describe()));
            }
            let url = self
                .cfg
                .proof_rpc_for(chain_id)
                .ok_or_else(|| "no Ethereum RPC for proofs is set".to_owned())?
                .to_owned();
            return Ok((Box::new(Borrowed(e.as_ref())), url));
        }
        if self.cfg.eth_source == "logos_module" {
            let m = self.logos_eth_for(chain_id);
            let desc = m.describe();
            return Ok((Box::new(m), desc));
        }
        let url = self
            .cfg
            .proof_rpc_for(chain_id)
            .ok_or_else(|| "no Ethereum RPC for proofs is set".to_owned())?
            .to_owned();
        Ok((Box::new(JsonRpc::new(&url)), url))
    }

    /// Read-only LEZ JSON-RPC client for deployment `d` (`rpc_override` in tests, else `d.lez_rpc`,
    /// wrapped in `lez::Patient`). Does not require a claim relay.
    pub(crate) fn lez_read_rpc_for(&self, d: &Deployment) -> Result<std::sync::Arc<dyn lez::LezRpc + Send + Sync>, String> {
        let raw: std::sync::Arc<dyn lez::LezRpc + Send + Sync> = match &self.relayed.rpc_override {
            Some(r) => r.clone(),
            None if !d.lez_rpc.is_empty() => std::sync::Arc::new(lez::Http::new(&d.lez_rpc)),
            None => return Err(format!("{} has no Logos RPC endpoint set", d.label)),
        };
        Ok(std::sync::Arc::new(lez::Patient::new(raw)))
    }

    /// Tells an `L1SigGate` deployment apart from the chain (`vault.verifier()` answering
    /// `CONTEST_WINDOW()`), read once per `(chain_id, vault)` and cached.
    pub(crate) fn committee_gate(&self, d: &Deployment) -> Result<Option<vault::CommitteeGate>, String> {
        let key = (d.chain_id, d.vault);
        if let Ok(cache) = self.relayed.gate_cache.lock() {
            if let Some(found) = cache.get(&key) {
                return Ok(found.clone());
            }
        }
        let eth = self.eth_for(d.chain_id)?;
        let probed = vault::probe_committee_gate(eth.as_ref(), &d.vault)?;
        if let Ok(mut cache) = self.relayed.gate_cache.lock() {
            cache.insert(key, probed.clone());
        }
        Ok(probed)
    }

    /// Stores a gate probe result already read (e.g. during `bridge_check`).
    pub(crate) fn cache_committee_gate(&self, chain_id: u64, vault: [u8; 20], gate: Option<vault::CommitteeGate>) {
        if let Ok(mut cache) = self.relayed.gate_cache.lock() {
            cache.insert((chain_id, vault), gate);
        }
    }

    /// Clears cached gate state (or all gate caches) for a chain when RPC settings change.
    pub(crate) fn clear_gate_caches_for_chain(&self, chain_id: u64) {
        if let Ok(mut cache) = self.relayed.gate_cache.lock() {
            cache.retain(|(c, _), _| *c != chain_id);
        }
        if let Ok(mut cache) = self.relayed.gate_state_cache.lock() {
            cache.retain(|(c, _), _| *c != chain_id);
        }
    }

    /// Reads the dynamic state of an `L1SigGate` (`checkpointTipId`, `halted`, `usable`,
    /// `pending`, `dispute`), paced via a 30 s per-gate cache. Returns `(state, fetched_now)`.
    pub(crate) fn committee_gate_state(&self, d: &Deployment, gate: &vault::CommitteeGate) -> Result<(vault::CommitteeGateState, bool), String> {
        let key = (d.chain_id, gate.address);
        let now = now_ms();
        if let Ok(cache) = self.relayed.gate_state_cache.lock() {
            if let Some((at, state)) = cache.get(&key) {
                if now.saturating_sub(*at) < GATE_STATE_FRESH_MS {
                    return Ok((state.clone(), false));
                }
            }
        }
        let eth = self.eth_for(d.chain_id)?;
        let state = vault::read_committee_gate_state(eth.as_ref(), gate)?;
        if let Ok(mut cache) = self.relayed.gate_state_cache.lock() {
            cache.insert(key, (now, state.clone()));
        }
        Ok((state, true))
    }

    fn cli(&self) -> Result<cli::Cli, String> {
        let program = self
            .cfg
            .cli
            .clone()
            .or_else(|| std::env::var("LEZ_BRIDGE_CLI").ok())
            .ok_or("the lez-bridge program is not set; choose it in Settings")?;
        let wallet = self
            .cfg
            .wallet_dir
            .clone()
            .or_else(|| std::env::var("LEE_WALLET_HOME_DIR").ok())
            // Names Wallet mode: the CLI only reads the chain and builds calls; it gets a wallet
            // folder of its own that holds no funds (made on first use).
            .or_else(|| self.cfg.names_wallet().then(|| self.data.join("reader-wallet").display().to_string()))
            .ok_or("the wallet folder is not set; choose it in Settings")?;
        let tmp = self.tmp_dir();
        let _ = util::private_dir(&tmp);
        Ok(cli::Cli { program: program.into(), wallet_dir: wallet.into(), sequencer: self.cfg.sequencer.clone(), tmp_dir: tmp })
    }

    fn wallet_cli(&self) -> Result<cli::Cli, String> {
        if !config::is_loopback(&self.cfg.sequencer) {
            return Err(format!(
                "the lez-bridge CLI only talks to a sequencer on this computer today, and {} is not one (CLI-CONTRACT.md §0.2)",
                self.cfg.sequencer
            ));
        }
        let c = self.cli()?;
        if self.cfg.names_wallet() && self.cfg.wallet_dir.is_none() && !c.wallet_dir.join("storage.json").exists() && cli::is_executable(&c.program) {
            // The reader wallet: `wallet check-health` makes it (its phrase is never shown; it
            // holds nothing).
            let _ = util::private_dir(&c.wallet_dir);
            let _ = cli::run(c.command(&["wallet".into(), "check-health".into()]), cli::SYNC_PATIENCE);
        }
        c.check()?;
        Ok(c)
    }

    /// Every job: the CLI's and, in Names Wallet mode, the wallet's.
    fn all_jobs(&self) -> Result<Vec<Value>, String> {
        let mut list: Vec<Value> = self
            .runner()
            .list()
            .into_iter()
            .map(|j| self.poll_waiting_job(j))
            .collect();
        if self.names_mode() {
            list.extend(self.wallet_jobs()?);
            list.sort_by_key(|j| std::cmp::Reverse(j["started"].as_u64().unwrap_or(0)));
        }
        Ok(list)
    }

    fn cli_job_state(&self, id: &str) -> Result<Value, String> {
        let job = self.runner().state(id)?;
        Ok(self.poll_waiting_job(job))
    }

    fn cli_job_rpc(&self, job: &Value) -> Result<std::sync::Arc<dyn lez::LezRpc + Send + Sync>, String> {
        let d = job["meta"]["deployment"]
            .as_str()
            .and_then(|n| self.deployment_named(n))
            .unwrap_or_else(|| self.deployment().clone());
        match self.lez_read_rpc_for(&d) {
            Ok(rpc) => Ok(rpc),
            Err(_) if !self.cfg.sequencer.is_empty() => Ok(std::sync::Arc::new(lez::Patient::new(
                std::sync::Arc::new(lez::Http::new(&self.cfg.sequencer)),
            ))),
            Err(e) => Err(e),
        }
    }

    /// Checks LEZ for a sent CLI job whose process exited with `not included` after `tx <64 hex>`.
    /// Polls `getTransaction` at most once every 10 s per job; on inclusion checks
    /// `getTransactionReceipt` (same as `sendback.rs`); on outage keeps waiting with
    /// `plain_outage_note`; after 30 minutes without inclusion
    /// says so (`overdue`) and keeps asking: a sent transaction is never called failed.
    fn poll_waiting_job(&self, job: Value) -> Value {
        if job["state"] != "running" || job["waiting_for_block"] != true {
            return job;
        }
        let Some(id) = job["id"].as_str() else {
            return job;
        };
        let Some(sent_tx) = job["sent_tx"].as_str().filter(|s| !s.is_empty()) else {
            return job;
        };

        let now = crate::retry::clock::now_ms();
        let sent_at = job["sent_at"].as_u64().unwrap_or(now);
        if let Some(prev) = job["last_tx_check_at"].as_u64() {
            if now >= prev && now.saturating_sub(prev) < jobs::tx_check_every_ms(prev.saturating_sub(sent_at)) {
                return job;
            }
        }

        let runner = self.runner();
        let rpc = match self.cli_job_rpc(&job) {
            Ok(r) => r,
            Err(_) => {
                let note = crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, None);
                runner.update_record(id, |r| {
                    r["last_tx_check_at"] = Value::from(now);
                    r["note"] = Value::from(note);
                });
                return runner.state(id).unwrap_or(job);
            }
        };

        match lez::tx_block(rpc.as_ref(), sent_tx) {
            Ok(Some(block)) => match lez::tx_receipt_cached(rpc.as_ref(), sent_tx) {
                Ok((lez::TxReceipt::Reverted, _)) => {
                    let msg = format!("This claim was included in Logos block {block} but reverted.");
                    let log = runner.whole_log(id);
                    let mut res = text::parse_claim(&log);
                    if let Some(obj) = res.as_object_mut() {
                        obj.remove("error");
                        obj.insert("tx".to_owned(), Value::from(sent_tx));
                        obj.insert("block".to_owned(), Value::from(block));
                        obj.insert("reverted".to_owned(), Value::from(true));
                    }
                    runner.update_record(id, |r| {
                        r["state"] = Value::from("failed");
                        r["waiting_for_block"] = Value::from(false);
                        r["overdue"] = Value::from(false);
                        r["finished"] = Value::from(now);
                        r["last_tx_check_at"] = Value::from(now);
                        r["note"] = Value::from(msg.clone());
                        r["result"] = res;
                        r["error"] = json!({
                            "code": "reverted",
                            "message": msg,
                            "local_only": false,
                        });
                    });
                }
                Ok((
                    lez::TxReceipt::Applied
                    | lez::TxReceipt::NotServed
                    | lez::TxReceipt::Missing
                    | lez::TxReceipt::Malformed,
                    _,
                )) => {
                    let log = runner.whole_log(id);
                    let mut res = text::parse_claim(&log);
                    if let Some(obj) = res.as_object_mut() {
                        obj.remove("error");
                        obj.insert("tx".to_owned(), Value::from(sent_tx));
                        obj.insert("block".to_owned(), Value::from(block));
                    }
                    // More pieces were to follow and never ran: the same command sends only what is missing.
                    let (step, steps) = (job["step"].as_u64().unwrap_or(0), job["steps"].as_u64().unwrap_or(1));
                    if step + 1 < steps {
                        let msg = format!("Piece {} of {steps} landed in Logos block {block}; the pieces after it were not sent. Run it again to send them.", step + 1);
                        runner.update_record(id, |r| {
                            r["state"] = Value::from("failed");
                            r["waiting_for_block"] = Value::from(false);
                            r["overdue"] = Value::from(false);
                            r["finished"] = Value::from(now);
                            r["last_tx_check_at"] = Value::from(now);
                            r["note"] = Value::from(msg.clone());
                            r["result"] = res;
                            r["error"] = json!({ "code": "partly_sent", "message": msg, "local_only": false });
                        });
                        return runner.state(id).unwrap_or(job);
                    }
                    runner.update_record(id, |r| {
                        r["state"] = Value::from("done");
                        r["phase"] = Value::from("done");
                        if let Some(list) = r["phases"].as_array_mut() {
                            if list.last().and_then(|p| p["phase"].as_str()) != Some("done") {
                                list.push(json!({ "phase": "done", "at": now }));
                            }
                        }
                        r["waiting_for_block"] = Value::from(false);
                        r["overdue"] = Value::from(false);
                        r["finished"] = Value::from(now);
                        r["last_tx_check_at"] = Value::from(now);
                        r["note"] = Value::Null;
                        r["error"] = Value::Null;
                        r["result"] = res;
                    });
                }
                Err(p) => {
                    let note = crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, p.retry_after);
                    runner.update_record(id, |r| {
                        r["last_tx_check_at"] = Value::from(now);
                        r["note"] = Value::from(note);
                    });
                }
            },
            Ok(None) => {
                let waited = now.saturating_sub(sent_at);
                if waited >= jobs::OVERDUE_MS {
                    let note = jobs::overdue_note(job["kind"].as_str().unwrap_or_default(), waited);
                    runner.update_record(id, |r| {
                        r["overdue"] = Value::from(true);
                        r["last_tx_check_at"] = Value::from(now);
                        r["note"] = Value::from(note);
                    });
                } else {
                    runner.update_record(id, |r| {
                        r["last_tx_check_at"] = Value::from(now);
                        r["note"] = Value::from(jobs::WAITING_FOR_BLOCK_NOTE);
                    });
                }
            }
            Err(p) => {
                let note = crate::retry::plain_outage_note(crate::retry::LEZ_NETWORK, p.retry_after);
                runner.update_record(id, |r| {
                    r["last_tx_check_at"] = Value::from(now);
                    r["note"] = Value::from(note);
                });
            }
        }
        runner.state(id).unwrap_or(job)
    }

    /// A recorded reply, in fixture mode.
    fn fixture(&self, method: &str) -> Option<String> {
        let dir = self.fixtures.as_ref()?;
        let text = std::fs::read_to_string(dir.join(format!("{method}.json")))
            .unwrap_or_else(|_| reply(Err(format!("fixture mode: no recorded reply for {method} in {}", dir.display()))));
        let mut v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "success": false, "value": null, "error": "bad fixture" }));
        v["fixture"] = Value::from(true);
        Some(v.to_string())
    }

    fn deployment(&self) -> &Deployment {
        &self.cfg.deployment
    }

    /// The deployment named `name`: this install's own when the name is the current one (its
    /// settings), else the built-in one, else one added from a bridge code (`bridges.rs`); none for
    /// an unknown or empty name.
    pub(crate) fn deployment_named(&self, name: &str) -> Option<Deployment> {
        if name.is_empty() {
            None
        } else if self.deployment().name == name {
            Some(self.deployment().clone())
        } else {
            config::builtin(name).or_else(|| self.added_deployment(name))
        }
    }

    /// The deployment a stored deposit was made on: the one kept with it, checked against its kept
    /// chain and vault. Never the current one by default: a deposit made on v3 is read on v3 after
    /// v4 became the default. Err: plain words and what to do (a deposit from an older build kept
    /// no deployment; Recover records it).
    pub(crate) fn deposit_deployment(&self, row: &Value) -> Result<Deployment, String> {
        let name = row["deployment"].as_str().unwrap_or_default();
        if name.is_empty() {
            return Err(NO_DEPLOYMENT_TEXT.to_owned());
        }
        let d = self.deployment_named(name).ok_or_else(|| {
            format!("This deposit was made on \"{name}\", a bridge this build of the app doesn't know, so its status can't be read. Nothing was read; update the app.")
        })?;
        let vault_ok = row["vault"].as_str().map_or(true, |v| util::eth_address(v).is_ok_and(|v| v == d.vault));
        let chain_ok = row["chain_id"].as_u64().map_or(true, |c| c == d.chain_id);
        if !vault_ok || !chain_ok {
            return Err(format!(
                "This deposit's stored vault is not the vault of {} in this build, so its status can't be read without guessing. Nothing was read; update the app.",
                config::plain_label(name)
            ));
        }
        Ok(d)
    }

    /// `{id, label, current, network}` of a deployment, for a reply row.
    pub(crate) fn deployment_view(&self, d: &Deployment) -> Value {
        json!({ "id": d.name, "label": config::plain_label(&d.name), "current": d.name == self.deployment().name, "network": d.network, "closed": d.closed })
    }

    // ── Registry ────────────────────────────────────────────────────────

    fn registry_now(&mut self) -> Result<Value, String> {
        if let Some((at, v)) = &self.registry_cache {
            if now_ms().saturating_sub(*at) < REGISTRY_FRESH_MS {
                return Ok(v.clone());
            }
        }
        let d = self.deployment().clone();
        let mut problems: Vec<(String, bool)> = Vec::new();
        // The LEZ side: read natively from the deployment's endpoint (no CLI needed: the Names
        // Wallet mode in Basecamp sets none), else through the developer CLI.
        let native = !d.lez_rpc.is_empty() && (self.names_mode() || self.wallet_cli().is_err());
        let lez = if native {
            let rpc: Box<dyn lez::LezRpc> = match &self.relayed.rpc_override {
                Some(r) => Box::new(lez::Patient::new(r.clone())),
                None => Box::new(lez::Patient::new(std::sync::Arc::new(lez::Http::new(&d.lez_rpc)))),
            };
            match util::lez_account(&d.bridge_program) {
                Ok(b) => match lez::show_json_detailed(rpc.as_ref(), &b) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        problems.push((format!("Logos bridge ({}): {}", d.network, e.message), e.transient));
                        None
                    }
                },
                Err(e) => {
                    problems.push((format!("Logos bridge ({}): {e}", d.network), false));
                    None
                }
            }
        } else {
            self.wallet_cli()
                .and_then(|c| c.show(&d.bridge_program))
                .map_err(|e| problems.push((format!("Logos bridge: {e}"), false)))
                .ok()
        };
        // A stand-in deployment has no attestation instance to read.
        let mut attest_problem: Option<(bool, String, bool, Option<&'static str>)> = None;
        let attest = if d.attest_program.is_empty() {
            None
        } else if self.cfg.cli.is_none() {
            match self.lez_read_rpc_for(&d) {
                Ok(rpc) => match lez::read_light_client_detailed(rpc.as_ref(), &d) {
                    Ok(lc) => Some(lc.to_attest_json()),
                    Err(e) => {
                        problems.push((format!("attestation: {}", e.message), e.transient));
                        let net = if e.transient { Some("lez") } else { None };
                        attest_problem = Some((false, e.message, e.transient, net));
                        None
                    }
                },
                Err(e) => {
                    problems.push((format!("attestation: {e}"), false));
                    attest_problem = Some((false, e, false, None));
                    None
                }
            }
        } else {
            match self.wallet_cli().and_then(|c| c.attest_show(&d.attest_program, &d.attest_instance, None)) {
                Ok(a) => Some(a),
                Err(e) => {
                    problems.push((format!("attestation: {e}"), false));
                    attest_problem = Some((false, e, false, None));
                    None
                }
            }
        };
        let eth = self.eth()?;
        let token_addrs: Vec<[u8; 20]> = d.tokens.iter().map(|t| t.eth_token).collect();
        let denoms_per: Vec<usize> = d
            .tokens
            .iter()
            .map(|t| {
                lez.as_ref()
                    .and_then(|l| l["tokens"].as_array()?.iter().find(|x| x["eth_token"].as_str() == Some(&eth::addr_hex(&t.eth_token)))?["denoms"].as_array().map(Vec::len))
                    .unwrap_or(3)
            })
            .collect();
        let is_eth_transient = |e: &str| crate::vault::is_transient_rpc_error(e) || eth::is_eth_module_setup_error(e);
        let vault = vault::read(eth.as_ref(), &d.vault, &token_addrs, &denoms_per)
            .map_err(|e| {
                // An empty answer looks like a broken endpoint; when nothing stands at that address, say that.
                let gone = eth.code_len(&d.vault) == Ok(0);
                problems.push((if gone { format!("Ethereum vault: {}", guard::NO_VAULT) } else { format!("Ethereum vault: {e}") }, !gone && is_eth_transient(&e)));
            })
            .ok();
        // The anchor's block, for its age: the attestation records a block hash only (Gloas).
        let anchor = attest.as_ref().and_then(|a| a["latest_anchor"]["value"].as_str().map(str::to_owned));
        let mut anchor_block_transient = false;
        let anchor_block = anchor.as_deref().and_then(|h| {
            eth.block_by_hash(h)
                .map_err(|e| {
                    let tr = is_eth_transient(&e);
                    anchor_block_transient = tr;
                    problems.push((format!("anchor block: {e}"), tr));
                })
                .ok()
                .flatten()
        });
        let finalized = eth
            .block("finalized")
            .map_err(|e| problems.push((format!("finalized block: {e}"), is_eth_transient(&e))))
            .ok();
        let lez_source = if native { format!("{} ({})", d.network, d.lez_rpc) } else { self.cfg.sequencer.clone() };
        let eth_desc = eth.describe();
        drop(eth);
        if lez.is_none() && vault.is_none() {
            let problem_texts: Vec<String> = problems.iter().map(|(t, _)| t.clone()).collect();
            return Err(problem_texts.join("; "));
        }
        let mut gate_unread = false;
        let committee_gate = if d.release != "never" && vault.is_some() {
            match self.committee_gate(&d) {
                Ok(Some(g)) => match self.committee_gate_state(&d, &g) {
                    Ok((s, _)) => Some(s),
                    Err(e) => {
                        gate_unread = true;
                        problems.push((format!("committee gate state: {e}"), is_eth_transient(&e)));
                        // Keep showing last known gate state during a transient outage instead of
                        // dropping it, while marking the registry partial so it retries.
                        self.relayed
                            .gate_state_cache
                            .lock()
                            .ok()
                            .and_then(|c| c.get(&(d.chain_id, g.address)).map(|(_, s)| s.clone()))
                    }
                },
                Ok(None) => None,
                Err(e) => {
                    gate_unread = true;
                    problems.push((format!("committee gate: {e}"), is_eth_transient(&e)));
                    None
                }
            }
        } else {
            None
        };
        let problem_texts: Vec<String> = problems.iter().map(|(t, _)| t.clone()).collect();
        let problems_transient = !problems.is_empty() && problems.iter().all(|(_, transient)| *transient);
        let eth_net = if self.cfg.eth_source == "logos_module" {
            crate::retry::ETH_MODULE_NETWORK
        } else {
            crate::retry::ETH_NETWORK
        };
        let status_note: Option<String> = if problems_transient {
            let lez_down = problems.iter().any(|(t, _)| t.starts_with("Logos bridge") || t.starts_with("attestation"));
            let eth_down = problems.iter().any(|(t, _)| {
                t.starts_with("Ethereum vault")
                    || t.starts_with("anchor block")
                    || t.starts_with("finalized block")
                    || t.starts_with("committee gate")
            });
            let net = match (lez_down, eth_down) {
                (true, true) => format!("{} and {}", crate::retry::LEZ_NETWORK, eth_net),
                (true, false) => crate::retry::LEZ_NETWORK.to_owned(),
                (false, true) => eth_net.to_owned(),
                (false, false) => eth_net.to_owned(),
            };
            Some(crate::retry::plain_outage_note(&net, None))
        } else {
            None
        };
        let mut v = shape_registry(
            &d,
            lez.as_ref(),
            vault.as_ref(),
            attest.as_ref(),
            attest_problem.as_ref(),
            anchor_block.as_ref(),
            anchor_block_transient,
            finalized.as_ref(),
            &problem_texts,
            problems_transient,
            &eth_desc,
            &lez_source,
        );
        if let Some(note) = status_note {
            v["status_note"] = json!(note);
        }
        if let Some(gs) = committee_gate {
            if v["vault"].is_object() {
                v["vault"]["committee_gate"] = gs.to_json(now_ms() / 1000);
            }
        }
        // A gate shown from memory is fine to look at, not to send money on.
        v["gate_unread"] = Value::from(gate_unread);
        if gate_unread && v["vault"].is_object() {
            v["deposits_open"] = guard::deposits_open(&d, &{ let mut r = v.clone(); r["vault"]["committee_gate"] = Value::Null; r }, &self.verifier_version(&d));
        } else {
            v["deposits_open"] = guard::deposits_open(&d, &v, &self.verifier_version(&d));
        }
        if problems_transient {
            self.registry_cache = None;
        } else {
            self.registry_cache = Some((now_ms(), v.clone()));
        }
        Ok(v)
    }

    /// `registry()` with whether this computer can make a payout's proof on this bridge: said before a deposit too.
    fn registry_and_helper(&mut self) -> Result<Value, String> {
        let mut v = self.registry_now()?;
        let d = self.deployment();
        if v["vault"].is_object() && d.release == "proof" {
            let missing = self.helper_for(d).err();
            v["payout_helper"] = json!({ "here": missing.is_none(), "reason": missing });
            // Known without asking anyone: a bridge with no service's address has no service.
            v["payout_service"] = json!({ "here": self.payout_url(d).is_some() });
        }
        Ok(v)
    }

    /// The proof verifier's `VERSION()` for `d`'s vault, read once (it can't change).
    fn verifier_version(&self, d: &Deployment) -> Result<String, String> {
        if d.release == "never" || !d.closed.is_empty() {
            return Err("not read".to_owned());
        }
        self.verifier_version_read(d)
    }

    /// The same also for a closed bridge: money still on its way out of one needs its proof as much.
    pub(crate) fn verifier_version_read(&self, d: &Deployment) -> Result<String, String> {
        let key = (d.chain_id, d.vault);
        if let Some(v) = self.relayed.verifier_cache.lock().ok().and_then(|c| c.get(&key).cloned()) {
            return Ok(v);
        }
        let v = guard::verifier_version(self.eth_for(d.chain_id)?.as_ref(), &d.vault)?;
        if let Ok(mut c) = self.relayed.verifier_cache.lock() {
            c.insert(key, v.clone());
        }
        Ok(v)
    }

    /// Refuses a deposit that could not arrive on LEZ (or come back), before the person sends anything.
    pub(crate) fn deposit_refusal(&mut self, row: &Value) -> Result<Option<String>, String> {
        #[cfg(test)]
        if self.relayed.deposit_guard_off {
            return Ok(None);
        }
        Ok(guard::refusal(&self.registry_now()?["deposits_open"], row))
    }

    fn token_info(&mut self, token: &str) -> Result<(config::Token, Value), String> {
        let t = self.deployment().token(token)?.clone();
        let reg = self.registry_now()?;
        let row = reg["tokens"].as_array().and_then(|l| l.iter().find(|r| r["symbol"] == t.symbol.as_str()).cloned()).ok_or("the registry has no row for this token")?;
        Ok((t, row))
    }

    // ── Deposits ────────────────────────────────────────────────────────

    pub(crate) fn log_budget(&self) -> std::time::Duration {
        #[cfg(test)]
        if let Some(b) = self.relayed.log_reader.budget_override {
            return b;
        }
        eth::DEFAULT_LOG_BUDGET
    }

    /// Shared vault-deposit reader for one deployment within `budget`: caches finalized blocks in
    /// the module's data folder and keeps multi-budget unfinalized tail progress in memory only.
    pub(crate) fn read_events_for(&mut self, d: &Deployment, budget: std::time::Duration) -> Result<VaultEvents, String> {
        self.read_events_for_typed(d, budget).map_err(|e| e.message)
    }

    pub(crate) fn read_events_for_typed(&mut self, d: &Deployment, budget: std::time::Duration) -> Result<VaultEvents, eth::VaultReadError> {
        let mut reader = std::mem::take(&mut self.relayed.log_reader);
        let outcome = (|| -> Result<VaultEvents, eth::VaultReadError> {
            let eth = self.eth_for(d.chain_id).map_err(eth::VaultReadError::from_eth_err)?;
            let _scope = eth::read_scope(eth.as_ref());
            let finalized = eth.block("finalized").map_err(eth::VaultReadError::from_eth_err)?;
            let count_raw = eth
                .call(&d.vault, &eth::calldata("depositCount()", &[]))
                .map_err(eth::VaultReadError::from_eth_err)?;
            let count = eth::Words(&count_raw).u64(0).map_err(eth::VaultReadError::from_eth_err)?;
            let latest = eth.block("latest").map_err(eth::VaultReadError::from_eth_err)?;
            let root_cfg = if !d.tokens.is_empty() && d.tokens.iter().all(|t| !t.denoms.is_empty()) {
                util::hex32(&d.cfg_id).ok()
            } else {
                None
            };
            let denom_lookup = |token: &[u8; 20], idx: u32| -> Option<u128> {
                d.tokens.iter().find(|t| &t.eth_token == token).and_then(|t| t.denoms.get(idx as usize).copied())
            };
            let root_check = root_cfg.map(|cfg_id| eth::VaultRootCheck { cfg_id, denoms: &denom_lookup });
            let read = eth::read_vault_deposits_typed(
                eth.as_ref(),
                &self.data,
                d.chain_id,
                &d.vault,
                d.vault_create_block,
                finalized.number,
                latest.number,
                count,
                budget,
                &mut reader,
                root_check.as_ref(),
            )?;
            Ok(match read {
                eth::DepositRead::Done(events) => VaultEvents::Done { events, finalized, latest: latest.number },
                eth::DepositRead::Reading(progress) => VaultEvents::Reading { progress, finalized },
            })
        })();
        self.relayed.log_reader = reader;
        outcome
    }

    #[cfg(test)]
    fn events(&mut self) -> Result<(Vec<eth::DepositEvent>, eth::BlockInfo, u64), String> {
        let d = self.deployment().clone();
        self.events_for(&d)
    }

    /// [`Self::events`] of deployment `d`'s vault (a deposit read on the deployment it was made on).
    #[cfg(test)]
    pub(crate) fn events_for(&mut self, d: &Deployment) -> Result<(Vec<eth::DepositEvent>, eth::BlockInfo, u64), String> {
        match self.read_events_for(d, self.log_budget())? {
            VaultEvents::Done { events, finalized, latest } => Ok((events, finalized, latest)),
            VaultEvents::Reading { progress, .. } => Err(format!("{}; try again to continue.", progress.message())),
        }
    }

    fn deposits_now(&mut self) -> Result<Value, String> {
        enum DepRead {
            Done(Vec<eth::DepositEvent>, eth::BlockInfo),
            Reading(Option<eth::ScanProgress>, Option<u64>),
            Outage(String),
            Failed(String),
        }
        self.give_back_refused_waits()?;
        let list = self.store().load()?["deposits"].as_array().cloned().unwrap_or_default();
        let cur = self.deployment().clone();
        let cur_has_attest = !cur.attest_program.is_empty();
        if list.is_empty() {
            return Ok(json!({ "deposits": [], "as_of": now_ms(), "has_attestation": cur_has_attest }));
        }
        let retry_now = crate::retry::clock::now_ms();
        let eth_net = if self.cfg.eth_source == "logos_module" {
            crate::retry::ETH_MODULE_NETWORK
        } else {
            crate::retry::ETH_NETWORK
        };
        let reg = self.registry_now().ok();
        let cur_anchor = reg.as_ref().and_then(|r| r["attestation"]["anchor_block"].as_u64());
        let cur_anchor_recorded = reg.as_ref().and_then(|r| r["attestation"]["anchor_recorded"].as_bool()).unwrap_or(true);
        let cur_pace = reg.as_ref().and_then(|r| r["attestation"]["pace"].as_str()).unwrap_or("ok").to_owned();
        let cur_anchor_age = reg.as_ref().and_then(|r| r["attestation"]["anchor_age_s"].as_u64()).unwrap_or(0);
        let cur_attest_reason: Option<String> = if cur_has_attest && cur_anchor.is_none() {
            let status = reg.as_ref().map(|r| &r["attestation_status"]);
            let transient = status.is_some_and(|s| s["transient"] == true);
            let outage_net = status.and_then(|s| s["outage_network"].as_str());
            if transient {
                let net = if outage_net == Some("eth") { eth_net } else { crate::retry::LEZ_NETWORK };
                Some(crate::retry::plain_outage_note(net, None))
            } else {
                status
                    .and_then(|s| s["reason"].as_str().map(str::to_owned))
                    .or_else(|| Some(LIGHT_CLIENT_UNAVAILABLE.to_owned()))
            }
        } else {
            None
        };
        let jobs = self.all_jobs().unwrap_or_default();
        let started = std::time::Instant::now();
        let budget = self.log_budget();
        let mut by_dep: std::collections::HashMap<String, DepRead> = std::collections::HashMap::new();
        let mut cur_finalized: Option<u64> = None;
        let mut any_reading = false;
        let mut scanned_sum = 0u64;
        let mut total_sum = 0u64;
        let mut out = Vec::new();
        let own: std::collections::HashSet<[u8; 32]> = list.iter().filter_map(|x| util::hex32(x["commitment"].as_str()?).ok()).collect();
        // Claims of this amount made by anyone but this computer, on the current bridge.
        let own_claimed = list.clone();
        let claimed_by_others = move |d: &Value| -> u64 {
            let all = reg.as_ref().and_then(|r| {
                let t = r["tokens"].as_array()?.iter().find(|t| t["symbol"] == d["symbol"])?;
                t["denoms"].get(d["denom_index"].as_u64()? as usize)?["lez_claims"].as_u64()
            });
            let ours = own_claimed.iter().filter(|x| x["claimed"] == true && x["symbol"] == d["symbol"] && x["denom_index"] == d["denom_index"]).count() as u64;
            all.unwrap_or(0).saturating_sub(ours)
        };
        let mut first_deposit_ts_by_dep: std::collections::HashMap<String, Option<u64>> = std::collections::HashMap::new();
        for mut d in list {
            let dep = match self.deposit_deployment(&d) {
                Ok(dep) => dep,
                Err(why) => {
                    let decimals = cur.token(d["symbol"].as_str().unwrap_or("")).map(|t| t.decimals).unwrap_or(18);
                    d["decimals"] = Value::from(decimals);
                    let mut row = public_view(&d);
                    row["denom_text"] = Value::from(d["denom"].as_str().and_then(|x| units(x).ok()).map(|n| format_amount(n, decimals)).unwrap_or_default());
                    row["has_attestation"] = Value::from(false);
                    row["stage"] = Value::from("unknown");
                    row["stage_text"] = Value::from(why.clone());
                    row["error"] = Value::from(why);
                    row["deployment"] = Value::Null;
                    row["recent_others"] = Value::Null;
                    row["guess"] = Value::Null;
                    row["timeline"] = json!([]);
                    out.push(row);
                    continue;
                }
            };
            if !by_dep.contains_key(&dep.name) {
                let dep_key = format!("deposits:{}", dep.name);
                if let Some((net, rem)) = self.relayed.backoff.active(&dep_key, retry_now) {
                    by_dep.insert(dep.name.clone(), DepRead::Outage(crate::retry::plain_outage_note(&net, Some(rem))));
                } else {
                    let elapsed = started.elapsed();
                    if any_reading && elapsed >= budget {
                        by_dep.insert(dep.name.clone(), DepRead::Reading(None, None));
                    } else {
                        let remaining = budget.saturating_sub(elapsed);
                        match self.read_events_for_typed(&dep, remaining) {
                            Ok(VaultEvents::Done { events, finalized, latest }) => {
                                self.relayed.backoff.reset(&dep_key);
                                if dep.name == cur.name {
                                    cur_finalized = Some(finalized.number);
                                }
                                let blocks = latest.saturating_sub(dep.vault_create_block).saturating_add(1);
                                scanned_sum = scanned_sum.saturating_add(blocks);
                                total_sum = total_sum.saturating_add(blocks);
                                by_dep.insert(dep.name.clone(), DepRead::Done(events, finalized));
                            }
                            Ok(VaultEvents::Reading { progress, finalized }) => {
                                self.relayed.backoff.reset(&dep_key);
                                any_reading = true;
                                if dep.name == cur.name {
                                    cur_finalized = Some(finalized.number);
                                }
                                scanned_sum = scanned_sum.saturating_add(progress.scanned);
                                total_sum = total_sum.saturating_add(progress.total);
                                by_dep.insert(dep.name.clone(), DepRead::Reading(Some(progress), Some(finalized.number)));
                            }
                            Err(e) => {
                                if e.transient {
                                    let (_, wait_s) = self.relayed.backoff.record_failure(&dep_key, retry_now, eth_net, None);
                                    by_dep.insert(dep.name.clone(), DepRead::Outage(crate::retry::plain_outage_note(eth_net, Some(wait_s))));
                                } else {
                                    by_dep.insert(dep.name.clone(), DepRead::Failed(e.message));
                                }
                            }
                        }
                    }
                }
            }
            let decimals = dep.token(d["symbol"].as_str().unwrap_or("")).map(|t| t.decimals).unwrap_or(18);
            d["decimals"] = Value::from(decimals);
            let has_attest = !dep.attest_program.is_empty();
            if d["claimed"] != true && d["account_kind"] != "public" && self.claimed_in_kept_blocks(&d, &dep).is_some() {
                d["claimed"] = Value::from(true);
                let _ = self.store().put_deposit(d.clone());
            }
            match &by_dep[&dep.name] {
                DepRead::Done(events, finalized) => {
                    let ev = events.iter().find(|e| hex0x(&e.commitment).eq_ignore_ascii_case(d["commitment"].as_str().unwrap_or("")));
                    let now_s = delay::now_s();
                    if let Some(e) = ev {
                        let existing_valid = d["deposit_time"]
                            .as_u64()
                            .is_some_and(|t| valid_deposit_time(t, None, now_s));
                        if !existing_valid {
                            if !d["deposit_time"].is_null() {
                                d["deposit_time"] = Value::Null;
                            }
                            if let Ok(eth) = self.eth_for(dep.chain_id) {
                                let first_block = events.iter().map(|x| x.block).min();
                                let first_ts_opt = match first_block {
                                    Some(fb) if fb < e.block => Some(
                                        *first_deposit_ts_by_dep.entry(dep.name.clone()).or_insert_with(|| {
                                            eth.block(&format!("0x{:x}", fb))
                                                .ok()
                                                .map(|b| b.timestamp)
                                                .filter(|&t| t > 0)
                                        }),
                                    ),
                                    _ => None,
                                };
                                if let Ok(b) = eth.block(&format!("0x{:x}", e.block)) {
                                    let valid = match first_ts_opt {
                                        Some(Some(min_ts)) => valid_deposit_time(b.timestamp, Some(min_ts), now_s),
                                        Some(None) => false,
                                        None => valid_deposit_time(b.timestamp, None, now_s),
                                    };
                                    if valid {
                                        d["deposit_time"] = Value::from(b.timestamp);
                                        let _ = self.store().put_deposit(d.clone());
                                    }
                                }
                            }
                        }
                    }
                    let is_current = dep.name == cur.name;
                    let dep_label = config::plain_label(&dep.name);
                    let anchor_number = if has_attest && is_current { cur_anchor } else { None };
                    let anchor_rec = if has_attest && is_current { cur_anchor_recorded } else { true };
                    let attest_unavail = if has_attest && is_current { cur_attest_reason.as_deref() } else { None };
                    let anchored_now = ev.is_some_and(|e| is_current && has_attest && anchor_rec && anchor_number.is_some_and(|a| e.block <= a));
                    let claimed_now = d["claimed"] == true
                        || jobs.iter().any(|j| j["subject"] == d["id"] && j["kind"] == "claim" && j["state"] == "done" && j["dry_run"] == false);
                    if anchored_now && !claimed_now {
                        if let Some(dep_id) = d["id"].as_str().map(str::to_owned) {
                            if let Ok(st) = delay::ensure_deposit_claim_after(&self.store(), &dep_id, now_s) {
                                d["claim_after"] = Value::from(st.ready_at);
                                if st.early_override {
                                    d["claim_early"] = Value::from(true);
                                }
                            }
                        }
                    }
                    let mut row = deposit_status(&d, ev, events, &own, if is_current { claimed_by_others(&d) } else { 0 }, finalized.number, anchor_number, anchor_rec, attest_unavail, has_attest, is_current, &dep_label, &jobs, now_s);
                    if is_current && has_attest {
                        guard::say_pace(&mut row, &cur_pace, cur_anchor_age);
                    }
                    if is_current && has_attest && ["included", "finalized", "waiting", "claimable"].contains(&row["stage"].as_str().unwrap_or("")) {
                        let was = arrival::KEPT.map(|k| d[k].clone());
                        let (stage, time, after) = (row["stage"].as_str().unwrap_or("").to_owned(), d["deposit_time"].as_u64(), d["claim_after"].as_u64().filter(|&t| t > 0));
                        row["arrival"] = arrival::deposit(&mut d, &stage, time, cur_anchor.is_some() && cur_attest_reason.is_none(), &cur_pace, delay::CLAIM_DELAY_MAX_S, after, now_s);
                        if was != arrival::KEPT.map(|k| d[k].clone()) {
                            let _ = self.store().put_deposit(d.clone());
                        }
                    }
                    row["deployment"] = self.deployment_view(&dep);
                    out.push(row);
                }
                DepRead::Reading(progress, _) => {
                    let mut row = public_view(&d);
                    row["denom_text"] = Value::from(d["denom"].as_str().and_then(|x| units(x).ok()).map(|n| format_amount(n, decimals)).unwrap_or_default());
                    row["has_attestation"] = Value::from(has_attest);
                    row["stage"] = Value::from("unknown");
                    row["stage_text"] = Value::from(progress.as_ref().map_or_else(|| "Reading the vault's deposits…".to_owned(), |p| p.message()));
                    row["reading"] = Value::from(true);
                    row["deployment"] = self.deployment_view(&dep);
                    row["recent_others"] = Value::Null;
                    row["guess"] = Value::Null;
                    row["timeline"] = json!([]);
                    out.push(row);
                }
                DepRead::Outage(note) => {
                    let mut row = public_view(&d);
                    row["denom_text"] = Value::from(d["denom"].as_str().and_then(|x| units(x).ok()).map(|n| format_amount(n, decimals)).unwrap_or_default());
                    row["has_attestation"] = Value::from(has_attest);
                    row["stage"] = Value::from("unknown");
                    row["stage_text"] = Value::from(note.clone());
                    row["note"] = Value::from(note.clone());
                    row["busy"] = Value::from(true);
                    row["error"] = Value::Null;
                    row["deployment"] = self.deployment_view(&dep);
                    row["recent_others"] = Value::Null;
                    row["guess"] = Value::Null;
                    row["timeline"] = json!([]);
                    out.push(row);
                }
                DepRead::Failed(e) => {
                    let mut row = public_view(&d);
                    row["denom_text"] = Value::from(d["denom"].as_str().and_then(|x| units(x).ok()).map(|n| format_amount(n, decimals)).unwrap_or_default());
                    row["has_attestation"] = Value::from(has_attest);
                    row["stage"] = Value::from("unknown");
                    row["stage_text"] = Value::from(e.clone());
                    row["error"] = Value::from(e.clone());
                    row["deployment"] = self.deployment_view(&dep);
                    row["recent_others"] = Value::Null;
                    row["guess"] = Value::Null;
                    row["timeline"] = json!([]);
                    out.push(row);
                }
            }
        }
        let finalized_block = cur_finalized.or_else(|| {
            by_dep.values().find_map(|r| match r {
                DepRead::Done(_, f) => Some(f.number),
                DepRead::Reading(_, f) => *f,
                DepRead::Outage(_) | DepRead::Failed(_) => None,
            })
        });
        let mut res = json!({
            "deposits": out,
            "as_of": now_ms(),
            "finalized_block": finalized_block,
            "anchor_block": cur_anchor,
            "has_attestation": cur_has_attest,
        });
        if cur_has_attest {
            res["light_client"] = json!({
                "checked": cur_anchor.is_some(),
                "anchor_block": cur_anchor,
                "update_cadence": "about every 4 h",
                "reason": cur_attest_reason,
            });
        }
        if any_reading {
            let msg = format!(
                "Reading the vault's deposits: {} of {} blocks",
                format_amount(u128::from(scanned_sum), 0),
                format_amount(u128::from(total_sum), 0)
            );
            res["reading"] = json!({ "scanned": scanned_sum, "total": total_sum, "message": msg });
        }
        Ok(res)
    }

    /// Writes the leaves under `anchor_number` and makes sure the storage proof and header for
    /// their root at the anchor are on disk. When no CLI is set, fetches the header RLP
    /// (`eth_getBlockByHash` on the deployment's Ethereum RPC) and the storage proof
    /// (`eth_getProof` on `proof_rpc_for`) natively, paced by in-memory + disk caching and counted
    /// in `eth_reads`. When a CLI is set, delegates to `cli.fetch_material` unchanged.
    pub(crate) fn claim_material(&mut self, d: &Value) -> Result<ClaimMaterial, String> {
        let reg = self.registry_now()?;
        let anchor = reg["attestation"]["anchor"].as_str().ok_or("the attestation instance has no recorded anchor yet")?.to_owned();
        if self.cfg.cli.is_none() && reg["attestation"]["anchor_recorded"] == false {
            return Err("the light client's latest anchor is not recorded on Logos yet".to_owned());
        }
        let anchor_number = reg["attestation"]["anchor_block"].as_u64().ok_or("the anchor's Ethereum block is unknown (the Ethereum RPC did not find it)")?;
        let dep = self.deployment().clone();
        let events = match self.read_events_for(&dep, self.log_budget())? {
            VaultEvents::Done { events, .. } => events,
            VaultEvents::Reading { progress, .. } => return Ok(ClaimMaterial::Reading(progress)),
        };
        let under: Vec<eth::DepositEvent> = events.iter().filter(|e| e.block <= anchor_number).cloned().collect();
        let Some(mine) = under.iter().find(|e| hex0x(&e.commitment).eq_ignore_ascii_case(d["commitment"].as_str().unwrap_or(""))) else {
            return Err(if events.iter().any(|e| hex0x(&e.commitment).eq_ignore_ascii_case(d["commitment"].as_str().unwrap_or(""))) {
                "insufficient finality: this deposit is newer than the attestation's latest anchor; it becomes claimable after the next attestation update".to_owned()
            } else {
                "this deposit has not been seen in the vault yet".to_owned()
            });
        };
        let leaf_index = mine.leaf_index;
        let root = hex0x(&under.last().unwrap().root);
        let tokens = reg["tokens"].as_array().cloned().unwrap_or_default();
        let denoms = |t: &[u8; 20], i: u32| -> Option<u128> {
            let row = tokens.iter().find(|r| r["eth_token"].as_str() == Some(&eth::addr_hex(t)))?;
            units(row["denoms"][i as usize]["value"].as_str()?).ok()
        };
        let leaves = store::leaves_text(&self.deployment().cfg_id, &under, &denoms)?;
        let mdir = self.data.join("material");
        util::private_dir(&mdir).map_err(|e| e.to_string())?;
        let leaves_path = mdir.join(format!("leaves-{}.txt", &root[2..14]));
        util::write_private(&leaves_path, leaves.as_bytes()).map_err(|e| e.to_string())?;
        let dir = mdir.join(format!("{}-{}", &anchor[2..14], &root[2..14]));
        let mut eth_reads = 0u32;
        if self.cfg.cli.is_none() {
            let deposit_root_slot = reg["lez"]["root_source"]["slot"]
                .as_u64()
                .unwrap_or(attested::DEFAULT_DEPOSIT_ROOT_SLOT);
            eth_reads = self
                .fetch_material_native(&dep, &root, &anchor, anchor_number, deposit_root_slot, &dir)
                .map_err(FetchMaterialError::into_message)?;
        } else if !dir.join("eth_getProof.json").exists() {
            let rpc = self.cfg.proof_rpc_for(self.deployment().chain_id).ok_or("no Ethereum RPC for proofs is set")?.to_owned();
            self.wallet_cli()?.fetch_material(self.deployment(), &rpc, &root, &anchor, &dir).map_err(|e| {
                format!("could not fetch the storage proof at the anchor from {rpc} ({e}). Public endpoints often serve only recent blocks; set an Ethereum RPC for proofs that keeps state history")
            })?;
        }
        Ok(ClaimMaterial::Ready { leaves: leaves_path, dir, root, anchor, anchor_number, leaf_index, eth_reads })
    }

    /// Fetches `header.rlp.hex` and `eth_getProof.json` natively when not already cached on disk,
    /// verifying both the header hash and the full Ethereum MPT account + storage trie proof
    /// before caching, writing, or reusing them. A saved file that fails verification is deleted
    /// and fetched again once. Returns the number of Ethereum RPC calls performed.
    pub(crate) fn fetch_material_native(
        &self,
        dep: &Deployment,
        root: &str,
        anchor: &str,
        anchor_number: u64,
        deposit_root_slot: u64,
        dir: &Path,
    ) -> Result<u32, FetchMaterialError> {
        let proof_path = dir.join("eth_getProof.json");
        let header_path = dir.join("header.rlp.hex");
        let anchor_bytes = util::hex32(anchor).map_err(FetchMaterialError::Other)?;
        let root_bytes = util::hex32(root).map_err(FetchMaterialError::Other)?;
        let slot = attested::deposit_root_slot_key(&root_bytes, deposit_root_slot);
        let mut eth_reads = 0u32;

        // 1. Execution header RLP (`eth_getBlockByHash` on the deployment's Ethereum RPC).
        let mut header_on_disk = false;
        let mut saved_header_failed = false;
        let mut header_opt: Option<(Vec<u8>, [u8; 32])> = None;
        if header_path.exists() {
            let loaded = std::fs::read_to_string(&header_path)
                .ok()
                .and_then(|text| util::hex_bytes(text.trim()).ok())
                .and_then(|bytes| {
                    attested::check_header_rlp_bytes(&bytes, &anchor_bytes).ok()?;
                    let sr = attested::state_root_from_header_rlp(&bytes).ok()?;
                    Some((bytes, sr))
                });
            if let Some(pair) = loaded {
                header_on_disk = true;
                header_opt = Some(pair);
            } else {
                let _ = std::fs::remove_file(&header_path);
                if let Ok(mut c) = self.relayed.header_rlp_cache.lock() {
                    c.remove(&(dep.chain_id, anchor_bytes));
                }
                saved_header_failed = true;
            }
        }
        if header_opt.is_none() && !saved_header_failed {
            if let Some(cached) = self
                .relayed
                .header_rlp_cache
                .lock()
                .ok()
                .and_then(|c| c.get(&(dep.chain_id, anchor_bytes)).cloned())
            {
                if attested::check_header_rlp_bytes(&cached, &anchor_bytes).is_ok() {
                    if let Ok(sr) = attested::state_root_from_header_rlp(&cached) {
                        header_opt = Some((cached, sr));
                    }
                }
                if header_opt.is_none() {
                    if let Ok(mut c) = self.relayed.header_rlp_cache.lock() {
                        c.remove(&(dep.chain_id, anchor_bytes));
                    }
                }
            }
        }
        let (header_rlp, state_root) = match header_opt {
            Some(pair) => pair,
            None => {
                let eth = self.eth_for(dep.chain_id).map_err(FetchMaterialError::Other)?;
                eth_reads += 1;
                let hdr_json = eth
                    .block_json_by_hash(anchor)
                    .map_err(FetchMaterialError::Other)?
                    .ok_or_else(|| FetchMaterialError::Other("the anchor's Ethereum block header was not found on the Ethereum RPC".to_owned()))?;
                let rlp = attested::verified_header_rlp_object(&hdr_json, &anchor_bytes)
                    .map_err(|r| FetchMaterialError::ProofInvalid(r.message))?;
                let sr = attested::state_root_from_header_rlp(&rlp)
                    .map_err(|r| FetchMaterialError::ProofInvalid(r.message))?;
                if let Ok(mut c) = self.relayed.header_rlp_cache.lock() {
                    c.insert((dep.chain_id, anchor_bytes), rlp.clone());
                }
                (rlp, sr)
            }
        };

        // 2. Storage proof (`eth_getProof` on `proof_rpc_for`), verified against `state_root`.
        let check_proof = |v: &Value| -> Result<(), crate::relayed::Refusal> {
            let parsed = attested::parse_and_check_storage_proof(v, &dep.vault, &slot)?;
            attested::verify_proof_trie(&state_root, &dep.vault, &slot, &parsed)
        };
        let cache_key = (dep.chain_id, dep.vault, anchor_bytes, slot);
        let mut proof_on_disk = false;
        let mut saved_proof_failed = false;
        let mut proof_opt: Option<Value> = None;

        if proof_path.exists() {
            let valid = util::read_json(&proof_path).and_then(|v| {
                check_proof(&v).ok()?;
                Some(v.get("result").filter(|r| r.is_object()).cloned().unwrap_or(v))
            });
            if let Some(v) = valid {
                proof_on_disk = true;
                proof_opt = Some(v);
            } else {
                let _ = std::fs::remove_file(&proof_path);
                if let Ok(mut c) = self.relayed.proof_cache.lock() {
                    c.remove(&cache_key);
                }
                saved_proof_failed = true;
            }
        }
        if proof_opt.is_none() && !saved_proof_failed {
            if let Some(cached) = self
                .relayed
                .proof_cache
                .lock()
                .ok()
                .and_then(|c| c.get(&cache_key).cloned())
            {
                if check_proof(&cached).is_ok() {
                    proof_opt = Some(cached);
                } else if let Ok(mut c) = self.relayed.proof_cache.lock() {
                    c.remove(&cache_key);
                }
            }
        }
        let proof_val = match proof_opt {
            Some(v) => v,
            None => {
                let (proof_eth, rpc) = self.proof_eth_for(dep.chain_id).map_err(FetchMaterialError::Other)?;
                eth_reads += 1;
                let raw = proof_eth.get_proof(&dep.vault, &[slot], anchor_number).map_err(|e| {
                    if self.cfg.eth_source == "logos_module" && self.eth_override.is_none() {
                        if eth::is_pruned_proof_error(&e) || eth::is_eth_module_setup_error(&e) {
                            FetchMaterialError::Other(e)
                        } else {
                            FetchMaterialError::Other(format!(
                                "could not fetch the storage proof at the anchor through {rpc} ({e})"
                            ))
                        }
                    } else {
                        FetchMaterialError::Other(format!(
                            "could not fetch the storage proof at the anchor from {rpc} ({e}). Public endpoints often serve only recent blocks; set an Ethereum RPC for proofs that keeps state history"
                        ))
                    }
                })?;
                if let Err(r) = check_proof(&raw) {
                    return Err(FetchMaterialError::ProofInvalid(attested::proof_mismatch_message(&rpc, &r.message)));
                }
                if let Ok(mut c) = self.relayed.proof_cache.lock() {
                    c.insert(cache_key, raw.clone());
                }
                raw
            }
        };

        if !header_on_disk || !proof_on_disk {
            util::private_dir(dir).map_err(|e| FetchMaterialError::Other(e.to_string()))?;
        }
        if !header_on_disk {
            let hex_line = format!("0x{}\n", util::to_hex(&header_rlp));
            util::write_private(&header_path, hex_line.as_bytes()).map_err(|e| FetchMaterialError::Other(e.to_string()))?;
        }
        if !proof_on_disk {
            let envelope = json!({ "jsonrpc": "2.0", "id": 1, "result": proof_val });
            util::write_private(&proof_path, envelope.to_string().as_bytes()).map_err(|e| FetchMaterialError::Other(e.to_string()))?;
        }
        Ok(eth_reads)
    }

    /// The CLI wallet mode's claim and what it reads on stdin: the deposit's secret goes through
    /// `--secret-file -` (stdin) when the CLI has it, never on argv; an older CLI gets `--secret`.
    fn claim_command(&self, d: &Value, leaves: &Path, dir: &Path, anchor: &str, index: u64, reveal: bool, dry_run: bool) -> Result<(std::process::Command, Option<Vec<u8>>), String> {
        let dep = self.deployment();
        let secret = d["secret"].as_str().ok_or("this deposit's secret is not on this computer")?;
        let mut a: Vec<String> = Vec::new();
        if dry_run {
            a.push("--dry-run".into());
        }
        for s in [
            "claim-attested", "--bridge", &dep.bridge_program, "--token-program", &dep.token_program, "--from", d["account"].as_str().unwrap_or_default(), "--eth-token",
            d["eth_token"].as_str().unwrap_or_default(), "--denom-index", &d["denom_index"].to_string(), "--denom", d["denom"].as_str().unwrap_or_default(), "--cfg-id",
            &dep.cfg_id, "--leaves", &leaves.display().to_string(), "--index", &index.to_string(), "--proof", &dir.join("eth_getProof.json").display().to_string(),
            "--anchor-block-hash", anchor, "--header-rlp", &dir.join("header.rlp.hex").display().to_string(),
        ] {
            a.push(s.to_owned());
        }
        if reveal {
            a.push("--reveal-recipient".into());
        }
        let cli = self.wallet_cli()?;
        if cli.json_mode() {
            a.extend(["--secret-file".to_owned(), "-".to_owned()]);
            return Ok((cli.command(&a), Some(secret.as_bytes().to_vec())));
        }
        // An older CLI without --secret-file: on argv, dry runs only (CLI-CONTRACT.md §0.4).
        a.extend(["--secret".to_owned(), secret.to_owned()]);
        Ok((cli.command(&a), None))
    }

    #[allow(dead_code)]
    pub(crate) fn leaf_index(&mut self, d: &Value) -> Result<Result<u64, eth::ScanProgress>, String> {
        let dep = self.deployment().clone();
        let events = match self.read_events_for(&dep, self.log_budget())? {
            VaultEvents::Done { events, .. } => events,
            VaultEvents::Reading { progress, .. } => return Ok(Err(progress)),
        };
        events
            .iter()
            .find(|e| hex0x(&e.commitment).eq_ignore_ascii_case(d["commitment"].as_str().unwrap_or("")))
            .map(|e| Ok(e.leaf_index))
            .ok_or_else(|| "this deposit has not been seen in the vault yet".to_owned())
    }

    fn claim_plan_now(&mut self, id: &str) -> Result<Value, String> {
        let mut d = self.store().deposit(id)?;
        let (leaves, dir, root, anchor, index) = match self.claim_material(&d)? {
            ClaimMaterial::Ready { leaves, dir, root, anchor, leaf_index, .. } => (leaves, dir, root, anchor, leaf_index),
            ClaimMaterial::Reading(progress) => {
                return Ok(json!({
                    "ok": false,
                    "reading": progress.to_json(),
                    "message": progress.message(),
                }));
            }
        };
        let (cmd, input) = self.claim_command(&d, &leaves, &dir, &anchor, index, false, true)?;
        let (code, out) = cli::run_input(cmd, input.as_deref(), std::time::Duration::from_secs(25))?;
        let parsed = text::parse_claim(&out);
        if parsed["error"]["code"] == "already_claimed" && d["claimed"] != true {
            d["claimed"] = Value::from(true);
            self.store().put_deposit(d.clone())?;
        }
        let now_s = delay::now_s();
        let ok_dry = code == Some(0) && parsed["error"].is_null();
        let delay_state = if ok_dry && d["claimed"] != true {
            Some(delay::ensure_deposit_claim_after(&self.store(), id, now_s)?)
        } else {
            delay::get_deposit_claim_delay(&self.store(), id)?
        };
        let status = self.deposits_now().ok().and_then(|v| v["deposits"].as_array()?.iter().find(|x| x["id"] == id).cloned()).unwrap_or(Value::Null);
        let set = status["anonymity_set"].as_u64();
        let claim_after = delay_state.as_ref().map(|s| s.ready_at).or_else(|| status["claim_after"].as_u64());
        let early = claim_after.is_none_or(|t| now_s < t);
        let override_recorded = delay_state.as_ref().is_some_and(|s| s.early_override) || d["claim_early"] == true;
        let private_target = d["account_kind"] != "public";
        let mut choices = json!({ "flow": "claim" });
        if let Some(n) = set {
            choices["anonymity_set"] = Value::from(n);
        }
        if let Some(n) = status["recent_others"].as_u64() {
            choices["recent_others"] = Value::from(n);
        }
        if !private_target {
            choices["public_account"] = Value::from(true);
        }
        if override_recorded {
            choices["claim_early"] = Value::from(true);
        }
        let reg = self.registry_now().ok();
        let sponsor = reg.as_ref().map(|r| r["lez"]["sponsor_amount"].clone()).unwrap_or(Value::Null);
        Ok(json!({
            "deposit": public_view(&status),
            "ok": ok_dry,
            "dry_run": parsed,
            "error": parsed["error"],
            "root": root,
            "anchor": anchor,
            "leaf_index": index,
            "recipient": parsed["recipient"],
            "recipient_kind": parsed["recipient_kind"],
            "sponsored": parsed["sponsor"].as_str().is_some_and(|s| s != "0"),
            "sponsor": sponsor,
            "claim_early": early,
            "claim_after": claim_after,
            "claim_delay": delay_state.as_ref().map_or(Value::Null, |s| s.to_claim_json(now_s)),
            "privacy": privacy::report(&choices)?,
            "proving": proving_note(&self.cfg),
            "sends_enabled": self.cfg.proving_enabled,
        }))
    }

    fn claim_now(&mut self, id: &str, options: &Value) -> Result<Value, String> {
        let (dry_run, forced) = self.send_mode(options)?;
        self.claim_with_mode(id, options, dry_run, forced)
    }

    pub(crate) fn claim_with_mode(&mut self, id: &str, options: &Value, dry_run: bool, forced: Option<String>) -> Result<Value, String> {
        let d = self.store().deposit(id)?;
        let cli_jobs = self.runner().list();
        // Claimed check runs first for both dry runs and real sends.
        if d["claimed"] == true
            || cli_jobs.iter().any(|j| j["kind"] == "claim" && j["subject"] == id && j["dry_run"] == false && j["state"] == "done")
        {
            return Err("This deposit was claimed already; nothing was sent.".to_owned());
        }
        if !dry_run
            && cli_jobs.iter().any(|j| j["kind"] == "claim" && j["subject"] == id && j["dry_run"] == false && j["state"] == "unknown")
        {
            return Err("An earlier claim job for this deposit ended while the module was stopped and its outcome is unknown; check your deposits and holdings before trying again. Nothing was sent.".to_owned());
        }
        let reveal = options["reveal_recipient"] == true;
        let mut choices = json!({ "flow": "claim", "confirm_weaker": options["confirm_weaker"] == true });
        if reveal {
            choices["reveal_recipient"] = Value::from(true);
        }
        if !dry_run && options["claim_early"] == true {
            choices["claim_early"] = Value::from(true);
        }
        if d["account_kind"] == "public" {
            choices["public_account"] = Value::from(true);
        }
        privacy::require_confirmation(&choices)?;
        // Build claim material FIRST so we never draw before the deposit is under the anchor.
        let (leaves, dir, _, anchor, index) = match self.claim_material(&d)? {
            ClaimMaterial::Ready { leaves, dir, root, anchor, leaf_index, .. } => (leaves, dir, root, anchor, leaf_index),
            ClaimMaterial::Reading(progress) => {
                return Ok(json!({
                    "reading": progress.to_json(),
                    "message": progress.message(),
                }));
            }
        };
        // A dry run neither draws, gates, nor records.
        // An already in-flight claim job is not blocked by the privacy delay (keeps busy/in-flight behavior).
        let in_flight = cli_jobs.iter().any(|j| j["kind"] == "claim" && j["subject"] == id && matches!(j["state"].as_str(), Some("running" | "paused")));
        let mut record_early_at = None;
        if !dry_run && !in_flight {
            let now_s = delay::now_s();
            let delay_state = delay::ensure_deposit_claim_after(&self.store(), id, now_s)?;
            if !delay_state.early_override {
                if delay::check_claim_gate(&delay_state, options, now_s)? {
                    record_early_at = Some(now_s);
                    choices["claim_early"] = Value::from(true);
                }
            } else {
                choices["claim_early"] = Value::from(true);
            }
        }
        let (cmd, input) = self.claim_command(&d, &leaves, &dir, &anchor, index, reveal, dry_run)?;
        let mut job = self.start_job(Spec {
            kind: "claim".into(),
            subject: id.to_owned(),
            steps: vec![cmd],
            inputs: vec![input],
            dry_run,
            guarded: !dry_run,
            prove_estimate_s: if d["account_kind"] == "public" { 0 } else { config::CLAIM_PROOF_ESTIMATE_S },
            peak_estimate_mb: config::CLAIM_PROOF_PEAK_MB,
            meta: json!({ "deposit": id, "deployment": self.deployment().name, "symbol": d["symbol"], "denom": d["denom"], "privacy": privacy::report(&choices)?["level"], "dry_run_forced": forced }),
        })?;
        if let Some(at) = record_early_at {
            delay::record_deposit_claim_early(&self.store(), id, at)?;
        }
        if let Some(why) = forced {
            job["dry_run_forced"] = Value::from(why);
        }
        Ok(job)
    }

    /// Whether a send runs for real: only with sends turned on, and never in this build's
    /// default settings. Returns (dry_run, why it was forced).
    fn send_mode(&self, options: &Value) -> Result<(bool, Option<String>), String> {
        if !self.cfg.proving_enabled {
            return Ok((true, Some("Sends are off in this build: this ran as a dry run (simulated, nothing proven or sent). Proving needs the memory guard set up and a CLI that reads secrets from a file.".to_owned())));
        }
        if options["dry_run"] != false {
            return Ok((true, None));
        }
        Err("real sends need the CLI to read secrets from a file (CLI-CONTRACT.md §0.4) and run under the memory guard; this build does not start them".to_owned())
    }

    /// A deposit request (see `make_deposit_request`); `public_ok` allows a public account.
    fn deposit_request_now(&mut self, token: &str, denom_index: &str, account: &str, public_ok: bool) -> Result<Value, String> {
        let (t, row) = self.token_info(token)?;
        if let Some(why) = self.deposit_refusal(&row)? {
            return Err(why);
        }
        let i: usize = denom_index.trim().parse().map_err(|_| "denomination index must be a number")?;
        let denom_row = row["denoms"].get(i).ok_or_else(|| format!("{} has {} denominations", t.symbol, row["denoms"].as_array().map_or(0, Vec::len)))?.clone();
        let denom = units(denom_row["value"].as_str().unwrap_or(""))?;
        let fee = units(denom_row["deposit_fee"].as_str().unwrap_or("0")).unwrap_or(0);
        let acct = account.trim().trim_start_matches("Private/").trim_start_matches("Public/").to_owned();
        util::lez_account(&acct)?;
        let cli = self.wallet_cli()?;
        let kind = cli
            .accounts()
            .ok()
            .and_then(|a| a["accounts"].as_array()?.iter().find(|x| x["account"] == acct.as_str()).and_then(|x| x["kind"].as_str().map(str::to_owned)))
            .unwrap_or_else(|| "unknown".to_owned());
        if kind == "public" && !public_ok {
            return Err("this is a public account: claiming into it publishes the deposit's secret and links your Ethereum address to it for good. Use a private account, or make_public_deposit_request with confirm_weaker".to_owned());
        }
        let d = self.deployment().clone();
        let secret = hex0x(&util::random32()?);
        let c = cli.commitment(&secret, &acct, &eth::addr_hex(&t.eth_token), &denom.to_string(), &d.cfg_id)?;
        let stored = store::new_deposit(&eth::addr_hex(&t.eth_token), &t.symbol, i as u32, denom, &acct, &kind, &c, &secret, "module");
        self.deposit_reply(&t, i, denom, fee, &c, &stored, &kind)
    }

    /// The deposit request's reply: the vault call (and approval), the EIP-681 link and its QR,
    /// the export text and the privacy report.
    #[allow(clippy::too_many_arguments)]
    /// The deposit desk's quote for one denomination: `(vaultFee, bridgeFee, total, feeBps)`.
    fn desk_quote(&self, desk: &[u8; 20], token: &[u8; 20], i: usize) -> Result<(u128, u128, u128, u64), String> {
        let eth = self.eth()?;
        let q = eth.call(desk, &vault::desk_quote_calldata(token, i as u32))?;
        let w = eth::Words(&q);
        let (vault_fee, bridge_fee, total) = (units(&w.dec(1)?)?, units(&w.dec(2)?)?, units(&w.dec(3)?)?);
        let bps = eth::Words(&eth.call(desk, &eth::calldata("feeBps()", &[]))?).u64(0)?;
        Ok((vault_fee, bridge_fee, total, bps))
    }

    fn deposit_reply(&self, t: &config::Token, i: usize, denom: u128, fee: u128, c: &str, stored: &Value, kind: &str) -> Result<Value, String> {
        let d = self.deployment().clone();
        let cbytes = util::hex32(c)?;
        let is_eth = t.eth_token == [0; 20];
        let vault_cs = util::checksum_address(&d.vault);
        // The deposit page's code for this deposit (web/deposit/src/lib/request.js, same bytes).
        let code = request::encode(d.chain_id, &d.vault, &t.eth_token, u8::try_from(i).map_err(|_| "denomination index above 255")?, denom, &cbytes)?;
        let link = request::url(request::PAGE_URL, &code);
        // What `receive_request` rebuilds this code from later, kept with the deposit: the
        // deployment's chain and vault (the rest is stored already), and the code itself to check
        // the rebuild against.
        let mut stored = stored.clone();
        if let Some(o) = stored.as_object_mut() {
            o.insert("chain_id".into(), Value::from(d.chain_id));
            o.insert("vault".into(), Value::from(eth::addr_hex(&d.vault)));
            o.insert("deployment".into(), Value::from(d.name.clone()));
            o.insert("request".into(), Value::from(code.clone()));
        }
        self.store().put_deposit(stored.clone())?;
        let stored = &stored;
        // Through the deposit desk (the bridge fee) when the deployment has one; else straight to
        // the vault. A desk deployment gets no direct-to-vault link (it would skip the fee).
        let desk = if d.desk.is_empty() { None } else { Some(util::eth_address(&d.desk)?) };
        let quote = desk.map(|k| self.desk_quote(&k, &t.eth_token, i));
        let (to, call, total, spender) = match (&desk, &quote) {
            (Some(k), Some(Ok((_, _, total, _)))) => (*k, vault::desk_deposit_calldata(&t.eth_token, i as u32, &cbytes), *total, *k),
            _ => (d.vault, vault::deposit_calldata(&t.eth_token, i as u32, &cbytes), denom + fee, d.vault),
        };
        // For the receipt at the end: what this deposit takes in all, and the part that is a fee.
        let mut stored = stored.clone();
        if !matches!(quote, Some(Err(_))) {
            stored["total_text"] = Value::from(format_amount(total, t.decimals));
            stored["fee_text"] = Value::from(format_amount(total - denom, t.decimals));
            self.store().put_deposit(stored.clone())?;
        }
        let stored = &stored;
        let mut steps = Vec::new();
        if desk.is_none() || matches!(quote, Some(Ok(_))) {
            let to_cs = util::checksum_address(&to);
            let via = if desk.is_some() { "the deposit desk" } else { "the vault" };
            if !is_eth {
                steps.push(json!({ "step": "approve", "to": util::checksum_address(&t.eth_token), "value": "0",
                    "data": hex0x(&vault::approve_calldata(&spender, total)), "text": format!("Approve {via} to take {} {}", format_amount(total, t.decimals), t.symbol) }));
            }
            steps.push(json!({ "step": "deposit", "to": to_cs, "value": if is_eth { total.to_string() } else { "0".to_owned() },
                "data": hex0x(&call), "text": format!("Deposit {} {} through {via}", format_amount(denom, t.decimals), t.symbol) }));
        }
        let eip681 = if desk.is_some() {
            None
        } else if is_eth {
            Some(format!("ethereum:{vault_cs}@{}/depositETH?uint32={i}&bytes32={c}&value={total}", d.chain_id))
        } else {
            Some(format!("ethereum:{vault_cs}@{}/deposit?address={}&uint32={i}&bytes32={c}", d.chain_id, util::checksum_address(&t.eth_token)))
        };
        let bridge_fee = match (&desk, &quote) {
            (Some(k), Some(Ok((vault_fee, bf, total, bps)))) => json!({
                "desk": util::checksum_address(k), "fee_bps": bps, "percent_text": format!("{}%", util::format_amount(u128::from(*bps), 2)),
                "amount": bf.to_string(), "amount_text": format_amount(*bf, t.decimals), "vault_fee": vault_fee.to_string(),
                "total": total.to_string(), "total_text": format_amount(*total, t.decimals),
                "text": format!("Bridge fee {} {} ({}% of {} {}); you send {} {} in all.", format_amount(*bf, t.decimals), t.symbol, util::format_amount(u128::from(*bps), 2), format_amount(denom, t.decimals), t.symbol, format_amount(*total, t.decimals), t.symbol),
            }),
            (Some(k), Some(Err(e))) => json!({ "desk": util::checksum_address(k), "error": format!("The bridge fee can't be read now ({e}); the deposit page reads it again before you send."), "total": null }),
            _ => Value::Null,
        };
        let fee_line = match bridge_fee["text"].as_str() {
            Some(text) => text.to_owned(),
            None => format!("deposit fee {}", format_amount(fee, t.decimals)),
        };
        let export = format!(
            "Logos bridge deposit request\n\nNetwork: {} (chain id {})\nVault: {vault_cs}\nToken: {} ({})\nAmount: {} {} ({fee_line})\nCommitment: {c}\nDeposit code: {code}\nOpen: {link}\n\n{}\nThe commitment does not reveal which Logos account receives the deposit. Keep this computer's bridge data backed up: the secret that claims this deposit is stored only here.\n",
            if d.chain_id == 11_155_111 { "Sepolia" } else { "Ethereum" },
            d.chain_id,
            t.symbol,
            if is_eth { "native ETH".to_owned() } else { util::checksum_address(&t.eth_token) },
            format_amount(denom, t.decimals),
            t.symbol,
            steps.iter().enumerate().map(|(n, s)| format!("Step {}: {}\n  to: {}\n  value (wei): {}\n  data: {}\n", n + 1, s["text"].as_str().unwrap(), s["to"].as_str().unwrap(), s["value"].as_str().unwrap(), s["data"].as_str().unwrap())).collect::<String>()
        );
        let mut choices = json!({ "flow": "deposit" });
        if kind == "public" {
            choices["public_account"] = Value::from(true);
        }
        Ok(json!({
            "deposit": public_view(stored),
            "symbol": t.symbol, "denom_text": format_amount(denom, t.decimals), "deposit_fee_text": format_amount(fee, t.decimals),
            "total": total.to_string(), "total_text": format_amount(total, t.decimals), "bridge_fee": bridge_fee,
            "vault": vault_cs, "chain_id": d.chain_id, "commitment": c, "account_kind": kind,
            "request": code, "request_url": link, "request_qr": qr::matrix(&link)?,
            "compare": compare::json(&cbytes),
            "steps": steps, "eip681": eip681, "qr": match &eip681 { Some(u) => qr::matrix(u)?, None => Value::Null }, "export_text": export,
            "send_in_basecamp": { "available": false, "reason": "Sending from Basecamp comes with the Logos Ethereum module. Until then, open the deposit code on the deposit page, or send these steps from any Ethereum wallet." },
            "privacy": privacy::report(&choices)?,
        }))
    }

    // ── Holdings ────────────────────────────────────────────────────────

    fn holdings_now(&mut self) -> Result<Value, String> {
        let path = self.data.join("holdings.json");
        let cached = util::read_json(&path);
        let age = cached.as_ref().and_then(|c| c["as_of"].as_u64()).map(|t| now_ms().saturating_sub(t));
        let busy = self.runner().busy();
        if age.map_or(true, |a| a > HOLDINGS_FRESH_MS) && busy.is_none() && start_refresh(&self.data) {
            let c = self.wallet_cli();
            let program = self.deployment().token_program.clone();
            let dep = self.deployment().clone();
            let p = path.clone();
            let dir = self.data.clone();
            let handle = std::thread::spawn(move || {
                let result = c.and_then(|c| c.balances(&program)).map(|b| shape_holdings(&dep, &b));
                let v = match result {
                    Ok(v) => json!({ "as_of": now_ms(), "value": v }),
                    Err(e) => json!({ "as_of": now_ms(), "error": e }),
                };
                let _ = util::write_private(&p, v.to_string().as_bytes());
                end_refresh(&dir);
            });
            if cached.is_none() {
                // First read: wait a little for it.
                // At most 8 s, well inside Basecamp's 20 s call limit; then "reading".
                for _ in 0..40 {
                    if handle.is_finished() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
        let now = util::read_json(&path);
        let refreshing = refreshing(&self.data);
        match now {
            Some(c) if c.get("value").is_some() => {
                let mut v = c["value"].clone();
                let age = now_ms().saturating_sub(c["as_of"].as_u64().unwrap_or(0));
                v["as_of"] = c["as_of"].clone();
                v["stale"] = Value::from(age > HOLDINGS_FRESH_MS);
                v["refreshing"] = Value::from(refreshing);
                if let Some(j) = busy {
                    v["note"] = Value::from(format!("the wallet is busy with job {}; balances refresh when it ends", j["id"].as_str().unwrap_or("")));
                }
                Ok(v)
            }
            Some(c) if c.get("error").is_some() && !refreshing => Err(c["error"].as_str().unwrap_or("could not read balances").to_owned()),
            _ => Ok(json!({ "reading": true, "message": "The wallet is catching up with the chain; balances appear in a moment." })),
        }
    }

    // ── Redemption ──────────────────────────────────────────────────────

    fn plan_redeem_now(&mut self, token: &str, amount: &str, eth_to: &str, relay_index: &str) -> Result<Value, String> {
        let (t, row) = self.token_info(token)?;
        let value = util::parse_amount(amount, t.decimals)?;
        let to = util::eth_address(eth_to)?;
        if util::bad_checksum(eth_to) {
            return Err("that address's capital letters don't match its checksum: it probably has a typo. Copy it again".to_owned());
        }
        let d = self.deployment().clone();
        if to == [0; 20] {
            return Err("the zero address can't receive a release".to_owned());
        }
        if to == d.vault {
            return Err("that is the bridge vault itself, which refuses to release to itself".to_owned());
        }
        let relay_index: usize = relay_index.trim().parse().map_err(|_| "relay fee choice must be 0 (none) or a menu number".to_owned())?;
        let denoms: Vec<u128> = row["denoms"].as_array().unwrap().iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect();
        let s = plan::split(value, &denoms)?;
        if s.pieces.is_empty() {
            return Err(format!("the smallest amount the bridge redeems is {} {}", format_amount(*denoms.iter().min().unwrap_or(&0), t.decimals), t.symbol));
        }
        let mut warnings: Vec<String> = Vec::new();
        if let Ok(eth) = self.eth() {
            match eth.code_len(&to) {
                Ok(n) if n > 0 => warnings.push(if t.eth_token == [0; 20] {
                    "This recipient is a contract. If it cannot receive ETH, the release fails and stays stuck: the recipient is fixed when you burn. Use an ordinary wallet address unless you are sure.".to_owned()
                } else {
                    format!("This recipient is a contract. Make sure it can hold {} and is not blocked by the token's issuer: the recipient is fixed when you burn.", t.symbol)
                }),
                Ok(_) => {}
                Err(e) => warnings.push(format!("Could not check whether the recipient is a contract ({e}).")),
            }
        }
        if t.eth_token != [0; 20] {
            warnings.push(format!("{}'s issuer can block addresses. A blocked recipient can't receive the release.", t.symbol));
        }
        let holdings = self.holdings_now()?;
        let mut accounts: Vec<(String, String, u128)> = holdings["accounts"]
            .as_array()
            .map(|a| {
                a.iter()
                    .flat_map(|acct| {
                        acct["tokens"].as_array().into_iter().flatten().filter(|x| x["symbol"] == t.symbol.as_str()).map(move |x| {
                            (acct["account"].as_str().unwrap_or("").to_owned(), acct["kind"].as_str().unwrap_or("").to_owned(), units(x["balance"].as_str().unwrap_or("0")).unwrap_or(0))
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        accounts.sort_by_key(|(_, kind, _)| if kind == "private" { 0 } else { 1 });
        let held: u128 = accounts.iter().map(|a| a.2).sum();
        if holdings.get("reading").is_none() && held < value - s.remainder {
            return Err(format!("you hold {} {} in this wallet, less than {}", format_amount(held, t.decimals), t.symbol, format_amount(value - s.remainder, t.decimals)));
        }
        let exits_possible = self.registry_now().map(|r| r["vault"]["exits_possible"] == true).unwrap_or(false);
        let cli = self.wallet_cli()?;
        let mut pieces = Vec::new();
        let mut any_public = false;
        let mut self_relay = false;
        for (i, count) in &s.pieces {
            let denom = denoms[*i];
            let menu: Vec<u128> = row["denoms"][*i]["relay_fee_menu"].as_array().map(|m| m.iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect()).unwrap_or_default();
            let relay_fee = if relay_index == 0 {
                self_relay = true;
                0
            } else {
                *menu.get(relay_index - 1).ok_or_else(|| format!("the relay-fee menu for {} {} has {} choice(s)", format_amount(denom, t.decimals), t.symbol, menu.len()))?
            };
            let withdraw_fee = units(row["denoms"][*i]["withdraw_fee"].as_str().unwrap_or("0")).unwrap_or(0);
            for _ in 0..*count {
                let pos = accounts.iter().position(|a| a.2 >= denom).ok_or_else(|| {
                    format!("no single account holds {} {} to burn as one piece; move holdings together first", format_amount(denom, t.decimals), t.symbol)
                })?;
                accounts[pos].2 -= denom;
                let (from, kind) = (accounts[pos].0.clone(), accounts[pos].1.clone());
                any_public |= kind == "public";
                let secret = hex0x(&util::random32()?);
                let e = cli.exit_commitment(&secret, &eth::addr_hex(&to), &eth::addr_hex(&t.eth_token), &denom.to_string(), &relay_fee.to_string(), &d.cfg_id)?;
                pieces.push(json!({
                    "denom_index": i, "denom": denom.to_string(), "denom_text": format_amount(denom, t.decimals),
                    "from": from, "from_kind": kind, "relay_fee": relay_fee.to_string(), "relay_fee_text": format_amount(relay_fee, t.decimals),
                    "withdraw_fee": withdraw_fee.to_string(), "receive": (denom - withdraw_fee - relay_fee).to_string(),
                    "receive_text": format_amount(denom - withdraw_fee - relay_fee, t.decimals),
                    "exit_commitment": e["exit_commitment"], "secret": secret, "burned": false,
                }));
            }
        }
        let receive: u128 = pieces.iter().filter_map(|p| units(p["receive"].as_str()?).ok()).sum();
        let mut payout = Value::Null;
        let mut choices = json!({ "flow": "redeem" });
        if any_public {
            choices["public_account"] = Value::from(true);
        }
        if self_relay {
            choices["self_relay"] = Value::from(true);
        }
        if exits_possible {
            let (needs, said) = self.payout_before_burn(self.deployment());
            payout = needs;
            warnings.extend(said);
        }
        if s.remainder > 0 {
            warnings.push(format!("{} {} is not a denomination and stays in your wallet.", format_amount(s.remainder, t.decimals), t.symbol));
        }
        let id = format!("rdm-{}", now_ms());
        let plan = json!({
            "id": id, "symbol": t.symbol, "eth_token": eth::addr_hex(&t.eth_token), "eth_to": util::checksum_address(&to), "pieces": pieces,
            "amount_text": format_amount(value - s.remainder, t.decimals), "receive_text": format_amount(receive, t.decimals), "relay_fee_index": relay_index,
            "warnings": warnings, "exits_possible": exits_possible, "payout": payout,
            "blocked": if exits_possible { Value::Null } else { Value::from(format!("{} Burning here would destroy your wrapped tokens for good, so only a dry run is offered.", no_release_line(self.deployment()))) },
            "privacy": privacy::report(&choices)?, "created": now_ms(),
        });
        self.store().put_redeem(plan.clone())?;
        Ok(public_view(&plan))
    }

    fn redeem_now(&mut self, plan_id: &str, options: &Value) -> Result<Value, String> {
        let plan = self.store().redeem(plan_id)?;
        let mut choices = plan["privacy"]["weakened_by"].as_array().cloned().unwrap_or_default().iter().fold(json!({ "flow": "redeem" }), |mut c, o| {
            if let Some(k) = o["key"].as_str() {
                c[k] = Value::from(true);
            }
            c
        });
        choices["confirm_weaker"] = Value::from(options["confirm_weaker"] == true);
        privacy::require_confirmation(&choices)?;
        let (mut dry_run, mut forced) = self.send_mode(options)?;
        if plan["exits_possible"] != true && !dry_run {
            dry_run = true;
            forced = Some(plan["blocked"].as_str().unwrap_or("this vault cannot release").to_owned());
        }
        if !dry_run {
            let cli_jobs = self.runner().list();
            let already_burned = plan["pieces"].as_array().is_some_and(|l| l.iter().any(|p| p["burned"] == true))
                || cli_jobs.iter().any(|j| j["kind"] == "redeem" && j["subject"] == plan_id && j["dry_run"] == false && j["state"] == "done");
            if already_burned {
                return Err("This redemption plan was already burned; nothing was sent.".to_owned());
            }
            if cli_jobs.iter().any(|j| j["kind"] == "redeem" && j["subject"] == plan_id && j["dry_run"] == false && j["state"] == "unknown") {
                return Err("An earlier burn job for this plan ended while the module was stopped and its outcome is unknown; check your holdings before trying again. Nothing was sent.".to_owned());
            }
        }
        let d = self.deployment().clone();
        let cli = self.wallet_cli()?;
        let definition = d.token(plan["symbol"].as_str().unwrap_or(""))?.definition.clone();
        let steps: Vec<std::process::Command> = plan["pieces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                let mut a: Vec<String> = Vec::new();
                if dry_run {
                    a.push("--dry-run".into());
                }
                for s in [
                    "burn", "--bridge", &d.bridge_program, "--token-program", &d.token_program, "--from", p["from"].as_str().unwrap_or_default(), "--definition", &definition,
                    "--amount", p["denom"].as_str().unwrap_or_default(), "--exit", p["exit_commitment"].as_str().unwrap_or_default(),
                ] {
                    a.push(s.to_owned());
                }
                cli.command(&a)
            })
            .collect();
        let private = plan["pieces"].as_array().unwrap().iter().any(|p| p["from_kind"] == "private");
        let mut job = self.start_job(Spec {
            kind: "redeem".into(),
            subject: plan_id.to_owned(),
            steps,
            inputs: vec![],
            dry_run,
            guarded: !dry_run,
            prove_estimate_s: if private { config::BURN_PROOF_ESTIMATE_S } else { 0 },
            peak_estimate_mb: config::BURN_PROOF_PEAK_MB,
            meta: json!({ "plan": plan_id, "symbol": plan["symbol"], "amount_text": plan["amount_text"], "dry_run_forced": forced }),
        })?;
        if let Some(why) = forced {
            job["dry_run_forced"] = Value::from(why);
        }
        Ok(job)
    }

    /// Best-effort lookup of a burned redeem piece's exit root and `releasableAt` on Ethereum,
    /// using the same vault read rules as send-backs: never stores `0` as a timestamp, and
    /// silently leaves `releasable_at` unknown if the exit root is not on-chain yet or unreadable.
    fn lookup_piece_releasable_at(
        &mut self,
        d: &Deployment,
        updates_cache: &mut Option<Option<Vec<sendback::Update>>>,
        eth_token_str: Option<&str>,
        piece: &mut Value,
        burned: bool,
        now_s: u64,
    ) -> bool {
        let mut changed = false;
        if piece["releasable_at"].as_u64() == Some(0) {
            piece["releasable_at"] = Value::Null;
            changed = true;
        }
        if d.release == "never" {
            return changed;
        }
        if piece["releasable_at"].as_u64().is_some_and(|a| a > 0 && now_s >= a) {
            return changed;
        }
        let Some(token) = eth_token_str.and_then(|s| util::eth_address(s).ok()) else {
            return changed;
        };
        let root = if let Some(r) = piece["root"].as_str().and_then(|s| util::hex32(s).ok()) {
            Some(r)
        } else if burned {
            let cfg_id = util::hex32(&d.cfg_id).ok();
            let denom = piece["denom"].as_str().and_then(|s| units(s).ok());
            let e_commit = piece["exit_commitment"].as_str().and_then(|s| util::hex32(s).ok());
            if let (Some(cfg_id), Some(denom), Some(e_commit)) = (cfg_id, denom, e_commit) {
                let leaf = sendback::exit_leaf(&cfg_id, &token, denom, &e_commit);
                if updates_cache.is_none() {
                    *updates_cache = Some(self.sb_updates_typed(d).ok().map(|(ups, _)| ups));
                }
                updates_cache
                    .as_ref()
                    .and_then(|opt| opt.as_ref())
                    .and_then(|ups| ups.iter().find(|u| u.leaves.contains(&leaf)))
                    .map(|u| {
                        piece["root"] = json!(hex0x(&u.exit_root));
                        changed = true;
                        u.exit_root
                    })
            } else {
                None
            }
        } else {
            None
        };
        let Some(root) = root else {
            return changed;
        };
        let at = self
            .eth_for(d.chain_id)
            .ok()
            .and_then(|eth| eth.call(&d.vault, &eth::calldata("releasableAt(address,bytes32)", &[eth::word_address(&token), root])).ok())
            .and_then(|raw| eth::Words(&raw).u64(0).ok());
        if let Some(at) = at.filter(|&t| t > 0) {
            if piece["releasable_at"].as_u64() != Some(at) {
                piece["releasable_at"] = json!(at);
                changed = true;
            }
        }
        changed
    }

    /// The person has read that exit `id` arrived.
    fn arrival_seen_now(&mut self, id: &str) -> Result<Value, String> {
        let (plan, k) = id.rsplit_once('-').and_then(|(p, k)| Some((p, k.parse::<usize>().ok()?))).ok_or("that is not an exit's id")?;
        let mut r = self.store().redeem(plan)?;
        let p = r["pieces"].get_mut(k).ok_or("this plan has no such piece")?;
        p["arrival_told"] = Value::from(true);
        self.store().put_redeem(r)?;
        Ok(json!({ "id": id, "seen": true }))
    }

    fn exits_now(&mut self) -> Result<Value, String> {
        let mut all = self.store().load()?;
        let jobs = self.all_jobs()?;
        let d = self.deployment().clone();
        // `gate_unread`: this bridge may well have an update gate, but it couldn't be read now.
        let (gate_state, gate_unread) = if d.release == "never" {
            (None, false)
        } else {
            match self.committee_gate(&d) {
                Ok(None) => (None, false),
                Ok(Some(g)) => self.committee_gate_state(&d, &g).map_or((None, true), |(s, _)| (Some(s), false)),
                Err(_) => (None, true),
            }
        };
        let now_s = delay::now_s();
        let mut store_changed = false;
        let mut updates_cache = None;
        let mut exits = Vec::new();
        let mut send_backs = all["send_backs"].as_array().cloned().unwrap_or_default();
        for r in all["redeems"].as_array_mut().unwrap() {
            let rid = r["id"].clone();
            let sym = r["symbol"].clone();
            let eth_token = r["eth_token"].as_str().map(str::to_owned);
            let eth_to = r["eth_to"].clone();
            let exits_possible = r["exits_possible"] == true;
            let here = r["deployment"].as_str().is_none_or(|n| n == d.name);
            let job = jobs.iter().find(|j| j["subject"] == rid && j["wallet"] != "names");
            for (k, p) in r["pieces"].as_array_mut().unwrap().iter_mut().enumerate() {
                // A Names Wallet plan proposes its pieces one by one, each its own wallet job.
                let wjob = jobs.iter().find(|j| j["wallet"] == "names" && j["subject"] == rid && j["meta"]["piece"] == k as u64);
                let burned = p["burned"] == true || job.is_some_and(|j| j["state"] == "done" && j["dry_run"] == false) || wjob.is_some_and(|j| j["state"] == "done");
                let stage = if burned {
                    "burned"
                } else if wjob.is_some_and(|j| j["state"] == "running") {
                    "proposed"
                } else if p["request"] == "unanswered" {
                    "unanswered"
                } else if wjob.is_some_and(|j| j["state"] == "cancelled") {
                    "not_sent"
                } else if job.is_some_and(|j| j["dry_run"] == true && j["state"] == "done") {
                    "simulated"
                } else {
                    "planned"
                };
                if exits_possible {
                    store_changed |= self.lookup_piece_releasable_at(&d, &mut updates_cache, eth_token.as_deref(), p, burned, now_s);
                }
                // Followed to its payout: one random wait for both records, whichever drew it first.
                let followed = p["send_back"].as_str().and_then(|id| send_backs.iter_mut().find(|s| s["id"] == id));
                if let Some(s) = followed.as_ref().filter(|s| s["release_after"].as_u64().is_some_and(|t| t > 0)) {
                    store_changed |= delay::copy_wait(s, p);
                }
                if let Some(rel_at) = p["releasable_at"].as_u64().filter(|&t| t > 0) {
                    if let Ok((_, changed)) = delay::ensure_exit_release_after(p, rel_at, now_s) {
                        store_changed |= changed;
                    }
                }
                if let Some(s) = followed.filter(|_| p["release_after"].is_u64()) {
                    store_changed |= delay::copy_wait(p, s);
                }
                let release_delay = delay::read_exit_release_delay(p);
                let mut row = json!({
                    "id": format!("{}-{k}", rid.as_str().unwrap_or("")),
                    "plan": rid, "symbol": sym, "denom_text": p["denom_text"], "eth_to": eth_to, "receive_text": p["receive_text"],
                    "relay_fee_text": p["relay_fee_text"], "fee_from": p.get("fee_from").cloned().unwrap_or(Value::Null), "exit_commitment": p["exit_commitment"], "job": wjob.map(|j| j["id"].clone()),
                    "stage": stage,
                    "release": release_unavailable(exits_possible, &d),
                    "elsewhere": !here,
                });
                if stage == "proposed" {
                    row["wallet_phase"] = wjob.map_or(Value::Null, |j| j["phase"].clone());
                }
                if let Some(st) = &release_delay {
                    row["release_after"] = Value::from(st.ready_at);
                    row["release_delay"] = st.to_release_json(now_s);
                    row["claim_early_override"] = Value::from(st.early_override);
                    let mut pchoices = json!({ "flow": "redeem" });
                    if p["from_kind"] == "public" {
                        pchoices["public_account"] = Value::from(true);
                    }
                    if p["relay_fee"].as_str().unwrap_or("0") == "0" {
                        pchoices["self_relay"] = Value::from(true);
                    }
                    if st.early_override {
                        pchoices["claim_early"] = Value::from(true);
                    }
                    if let Ok(rep) = privacy::report(&pchoices) {
                        row["privacy"] = rep;
                    }
                }
                if let Some(sb) = p["send_back"].as_str() {
                    row["send_back"] = Value::from(sb);
                }
                row["can_follow"] = Value::from(d.release == "proof" && exits_possible && burned && p["key_index"].is_u64() && here);
                if stage == "unanswered" {
                    row["note"] = Value::from("Your Names Wallet didn't answer when this burn was proposed; check the Names app before making a new plan.");
                }
                let burn_block = p["burn_block"]
                    .as_u64()
                    .or_else(|| wjob.and_then(|j| j["result"]["block"].as_u64()))
                    .or_else(|| job.and_then(|j| j["result"]["block"].as_u64()));
                if let Some(b) = burn_block {
                    row["burn_block"] = Value::from(b);
                }
                if let Some(tx) = wjob.and_then(|j| j["result"]["tx"].as_str()).or_else(|| job.and_then(|j| j["result"]["tx"].as_str())) {
                    row["lez_tx"] = Value::from(tx);
                }
                if stage == "burned" && here && exits_possible && d.release == "proof" && (gate_state.is_some() || gate_unread) {
                    let status = gate_state.as_ref().map(|s| vault::committee_exit_status(s, burn_block, now_s));
                    // An update that doesn't hold this burn keeps the next one out until it is through.
                    let older = gate_state.as_ref().and_then(|s| (s.pending.accepted_at != 0 && burn_block.is_some_and(|b| s.pending.block_id < b)).then(|| s.pending.accepted_at + s.gate.contest_window_s));
                    let kept = |p: &Value| arrival::KEPT.map(|k| p[k].clone());
                    let was = kept(p);
                    // Skipping ends the random wait only: the vault pays nobody before its own delay is over.
                    let vault_until = p["releasable_at"].as_u64().filter(|&t| t > 0);
                    let ready = release_delay.as_ref().map(|st| if st.early_override { now_s.max(vault_until.unwrap_or(0)).min(st.ready_at) } else { st.ready_at });
                    row["arrival"] = arrival::exit(p, status.as_ref(), older, d.bridge["min_release_delay"].as_u64().unwrap_or(0), delay::RELEASE_DELAY_MAX_S, vault_until, ready, now_s);
                    store_changed |= was != kept(p);
                }
                // For the receipt: when the wallet's burn was in a block, or else when this app first followed it.
                if stage == "burned" {
                    row["sent_time"] = wjob.or(job).and_then(|j| j["finished"].as_u64()).map(|ms| Value::from(ms / 1000)).unwrap_or(p["arrival_since"].clone());
                }
                // Followed by this app and not yet read by the person: an arrival is news also after a restart.
                row["arrival_new"] = Value::from(stage == "burned" && p["arrival_since"].is_u64() && p["arrival_told"] != true);
                if let Some(state) = &gate_state {
                    if stage == "burned" {
                        let status = vault::committee_exit_status(state, burn_block, now_s);
                        row["update_status"] = status;
                    }
                    if let Some(notice) = state.notice() {
                        row["gate_notice"] = Value::from(notice);
                    }
                }
                exits.push(row);
            }
        }
        if store_changed {
            if !send_backs.is_empty() {
                all["send_backs"] = Value::from(send_backs);
            }
            let _ = self.store().save(&all);
        }
        let mut out = json!({ "exits": exits });
        if let Some(state) = &gate_state {
            out["gate"] = state.to_json(now_s);
        }
        Ok(out)
    }

    // ── Admin ───────────────────────────────────────────────────────────

    fn admin_status_now(&mut self) -> Result<Value, String> {
        let reg = self.registry_now()?;
        let mine: Vec<String> = self
            .wallet_cli()
            .and_then(|c| c.accounts())
            .map(|a| a["accounts"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x["account"].as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let admin = reg["lez"]["admin"].as_str().unwrap_or("").to_owned();
        let freezer = reg["lez"]["freezer"].as_str().unwrap_or("").to_owned();
        let holds_admin = mine.contains(&admin);
        let holds_freezer = mine.contains(&freezer);
        let lez_op = |op: &str, title: &str, needs: bool| {
            json!({ "op": op, "title": title, "side": "lez", "available": needs,
                    "reason": if needs { Value::from("runs through the lez-bridge CLI as a dry run in this build") } else { Value::from("this wallet does not hold the key this needs") } })
        };
        let eth_admin = reg["vault"]["admin"].as_str().unwrap_or("").to_owned();
        let eth_freezer = reg["vault"]["freezer"].as_str().unwrap_or("").to_owned();
        let eth_pending_admin = reg["vault"]["pending_admin"].as_str().unwrap_or("").to_owned();
        let eth_fee_recipient = reg["vault"]["fee_recipient"].as_str().unwrap_or("").to_owned();
        let eth_admin_delay_s = reg["vault"]["admin_delay_s"].as_u64();
        let eth_op = |op: &str, from: &str| {
            let title = admin_eth::action_title(op).expect("every listed Ethereum admin op has a plain title");
            let (from_addr, from_alt, reason) = match from {
                "admin" => (
                    if eth_admin.is_empty() { Value::Null } else { Value::from(eth_admin.clone()) },
                    Value::Null,
                    format!("Builds transaction steps to send from the vault admin ({eth_admin})."),
                ),
                "freezer or admin" => {
                    let no_freezer = eth_freezer.is_empty() || eth_freezer.eq_ignore_ascii_case("0x0000000000000000000000000000000000000000") || eth_freezer.eq_ignore_ascii_case(&eth_admin);
                    if no_freezer {
                        (
                            if eth_admin.is_empty() { Value::Null } else { Value::from(eth_admin.clone()) },
                            Value::Null,
                            format!("Builds transaction steps to send from the freezer / admin ({eth_admin})."),
                        )
                    } else {
                        (
                            Value::from(eth_freezer.clone()),
                            if eth_admin.is_empty() { Value::Null } else { Value::from(eth_admin.clone()) },
                            format!("Builds transaction steps to send from the freezer ({eth_freezer}) or the admin ({eth_admin})."),
                        )
                    }
                }
                "pending_admin" => (
                    if eth_pending_admin.is_empty() { Value::Null } else { Value::from(eth_pending_admin.clone()) },
                    Value::Null,
                    format!("Builds transaction steps to send from the proposed admin ({eth_pending_admin})."),
                ),
                _ => (
                    Value::Null,
                    Value::Null,
                    format!("Builds transaction steps anyone can send; accrued fees go to the fee recipient ({eth_fee_recipient})."),
                ),
            };
            json!({
                "op": op,
                "title": title,
                "side": "ethereum",
                "available": true,
                "from": from,
                "from_address": from_addr,
                "from_alt_address": from_alt,
                "reason": reason,
            })
        };
        Ok(json!({
            "lez": { "admin": admin, "freezer": freezer, "this_wallet_is_admin": holds_admin, "this_wallet_is_freezer": holds_freezer,
                     "mint_frozen": reg["lez"]["mint_frozen"], "burn_frozen": reg["lez"]["burn_frozen"], "sponsor_amount": reg["lez"]["sponsor_amount"],
                     "float": reg["lez"]["float"], "claims_float_covers": reg["lez"]["claims_float_covers"], "root_source": reg["lez"]["root_source"] },
            "ethereum": {
                "vault": reg["deployment"]["vault"],
                "chain_id": reg["deployment"]["chain_id"],
                "admin": reg["vault"]["admin"],
                "freezer": reg["vault"]["freezer"],
                "fee_recipient": reg["vault"]["fee_recipient"],
                "pending_admin": reg["vault"]["pending_admin"],
                "admin_delay_s": reg["vault"]["admin_delay_s"],
                "admin_delay_text": eth_admin_delay_s.map(util::duration_text),
                "deposits_frozen": reg["vault"]["deposits_frozen"],
                "releases_frozen": reg["vault"]["releases_frozen"],
                "reclaims_frozen": reg["vault"]["reclaims_frozen"],
                "min_release_delay_s": reg["vault"]["min_release_delay_s"],
                "global_cap": reg["vault"]["global_cap"],
                "exits_possible": reg["vault"]["exits_possible"],
            },
            "attestation": reg["attestation"],
            "tokens": reg["tokens"],
            "operations": [
                lez_op("freeze", "Freeze minting or burning (all tokens or one)", holds_freezer || holds_admin),
                lez_op("unfreeze", "Unfreeze minting or burning", holds_admin),
                lez_op("set_sponsor", "Set the sponsor amount per claim", holds_admin),
                lez_op("fund_float", "Top up the float (anyone, from a public account)", !mine.is_empty()),
                lez_op("register_token", "Register a token on Logos", holds_admin),
                eth_op("eth_register_token", "admin"),
                eth_op("eth_deregister_token", "admin"),
                eth_op("eth_add_denomination", "admin"),
                eth_op("eth_set_fees", "admin"),
                eth_op("eth_set_relay_menu", "admin"),
                eth_op("eth_set_caps", "admin"),
                eth_op("eth_set_global_caps", "admin"),
                eth_op("eth_set_cap_weight", "admin"),
                eth_op("eth_set_release_delay", "admin"),
                eth_op("eth_freeze", "freezer or admin"),
                eth_op("eth_freeze_all", "freezer or admin"),
                eth_op("eth_freeze_reclaims", "freezer or admin"),
                eth_op("eth_unfreeze", "admin"),
                eth_op("eth_unfreeze_all", "admin"),
                eth_op("eth_unfreeze_reclaims", "admin"),
                eth_op("eth_set_freezer", "admin"),
                eth_op("eth_propose_admin", "admin"),
                eth_op("eth_accept_admin", "pending_admin"),
                eth_op("eth_set_fee_recipient", "admin"),
                eth_op("eth_withdraw_fees", "anyone"),
                eth_op("eth_cancel", "freezer or admin"),
            ],
            "updater": { "available": false, "reason": "The operator's light-client loop keeps this instance current with public Logos transactions (no proof): a finality update once Sepolia has finalized past it, a period update once per sync-committee period. This app reads the instance; it never sends updates." },
            "as_of": reg["as_of"],
        }))
    }

    fn admin_action_now(&mut self, a: &Value) -> Result<Value, String> {
        let op = a["op"].as_str().ok_or("give an op")?;
        if op.starts_with("eth_") {
            return self.admin_eth_plan_now(a);
        }
        let status = self.admin_status_now()?;
        let d = self.deployment().clone();
        let admin = status["lez"]["admin"].as_str().unwrap_or("").to_owned();
        let freezer = status["lez"]["freezer"].as_str().unwrap_or("").to_owned();
        let token_arg = |a: &Value| -> Result<Vec<String>, String> {
            match a["token"].as_str().filter(|t| !t.is_empty()) {
                Some(t) => Ok(vec!["--eth-token".into(), eth::addr_hex(&d.token(t)?.eth_token)]),
                None => Ok(vec![]),
            }
        };
        let sides = |a: &Value| -> Result<Vec<String>, String> {
            let mut v = Vec::new();
            if a["mint"] == true {
                v.push("--mint".to_owned());
            }
            if a["burn"] == true {
                v.push("--burn".to_owned());
            }
            if v.is_empty() {
                return Err("choose minting, burning or both".to_owned());
            }
            Ok(v)
        };
        let mut args: Vec<String> = match op {
            "freeze" => {
                let by = if status["lez"]["this_wallet_is_freezer"] == true { freezer } else { admin };
                let mut v = vec!["freeze".into(), "--bridge".into(), d.bridge_program.clone(), "--by".into(), by];
                v.extend(token_arg(a)?);
                v.extend(sides(a)?);
                v
            }
            "unfreeze" => {
                let mut v = vec!["unfreeze".into(), "--bridge".into(), d.bridge_program.clone(), "--admin".into(), admin];
                v.extend(token_arg(a)?);
                v.extend(sides(a)?);
                v
            }
            "set_sponsor" => vec!["set-sponsor".into(), "--bridge".into(), d.bridge_program.clone(), "--admin".into(), admin, "--amount".into(), units(a["amount"].as_str().unwrap_or(""))?.to_string()],
            "fund_float" => vec![
                "fund-float".into(), "--bridge".into(), d.bridge_program.clone(), "--from".into(), util::lez_account(a["from"].as_str().unwrap_or("")).map(|_| a["from"].as_str().unwrap().to_owned())?,
                "--amount".into(), units(a["amount"].as_str().unwrap_or(""))?.to_string(),
            ],
            "register_token" => {
                let denoms: Vec<String> = a["denoms"].as_array().ok_or("give denoms")?.iter().map(|x| units(x.as_str().unwrap_or("")).map(|n| n.to_string())).collect::<Result<_, _>>()?;
                vec![
                    "register".into(), "--bridge".into(), d.bridge_program.clone(), "--admin".into(), admin, "--eth-token".into(),
                    eth::addr_hex(&util::eth_address(a["eth_token"].as_str().unwrap_or(""))?), "--definition".into(), a["definition"].as_str().unwrap_or("").to_owned(),
                    "--decimals".into(), a["decimals"].as_u64().ok_or("give decimals")?.to_string(), "--denoms".into(), denoms.join(","),
                ]
            }
            _ => return Err(format!("unknown admin op \"{op}\"")),
        };
        let (dry_run, forced) = self.send_mode(a)?;
        let kind = format!("admin-{}", op.replace('_', "-"));
        if !dry_run {
            let cli_jobs = self.runner().list();
            if cli_jobs.iter().any(|j| j["kind"] == kind.as_str() && j["dry_run"] == false && j["state"] == "unknown") {
                return Err(format!("An earlier {op} admin job ended while the module was stopped and its outcome is unknown; check admin_status before trying again. Nothing was sent."));
            }
        }
        if dry_run {
            args.insert(0, "--dry-run".into());
        }
        let cmd = self.wallet_cli()?.command(&args);
        let mut job = self.start_job(Spec {
            kind,
            subject: op.to_owned(),
            steps: vec![cmd],
            inputs: vec![],
            dry_run,
            guarded: false,
            prove_estimate_s: 0,
            peak_estimate_mb: 0,
            meta: json!({ "action": a, "dry_run_forced": forced }),
        })?;
        if let Some(why) = forced {
            job["dry_run_forced"] = Value::from(why);
        }
        Ok(job)
    }
    fn admin_eth_plan_now(&mut self, a: &Value) -> Result<Value, String> {
        let d = self.deployment().clone();
        let eth = self.eth_for(d.chain_id)?;
        admin_eth::plan(eth.as_ref(), &d, a)
    }

    fn admin_eth_pending_now(&mut self) -> Result<Value, String> {
        let d = self.deployment().clone();
        let mut span_hints = self.relayed.log_reader.chain_span_hints(d.chain_id);
        let (val, primary_key, has_fb, learned_spans) = {
            let eth = self.eth_for(d.chain_id)?;
            let primary_key = eth.provider_key();
            let has_fb = eth.has_fallbacks();
            let (val, learned) = admin_eth::pending_with_spans(eth.as_ref(), &d, &mut span_hints)?;
            (val, primary_key, has_fb, learned)
        };
        for (owner, span) in learned_spans {
            self.relayed.log_reader.record_provider_span(d.chain_id, &owner, &primary_key, has_fb, span);
        }
        Ok(val)
    }
}

/// An `EthSource` borrowed from the test override.
struct Borrowed<'a>(&'a (dyn EthSource + Send));

impl EthSource for Borrowed<'_> {
    fn describe(&self) -> String {
        self.0.describe()
    }
    fn provider_key(&self) -> String {
        self.0.provider_key()
    }
    fn active_provider(&self) -> String {
        self.0.active_provider()
    }
    fn has_fallbacks(&self) -> bool {
        self.0.has_fallbacks()
    }
    fn provider_spans_snapshot(&self) -> Vec<(String, u64)> {
        self.0.provider_spans_snapshot()
    }
    fn enter_read_scope(&self) {
        self.0.enter_read_scope();
    }
    fn leave_read_scope(&self) {
        self.0.leave_read_scope();
    }
    fn mark_provider_short(&self, provider: &str) -> bool {
        self.0.mark_provider_short(provider)
    }
    fn call(&self, to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        self.0.call(to, data)
    }
    fn call_from(&self, from: &[u8; 20], to: &[u8; 20], data: &[u8]) -> Result<Vec<u8>, String> {
        self.0.call_from(from, to, data)
    }
    fn calls(&self, to: &[u8; 20], data: &[Vec<u8>]) -> Result<Vec<Result<Vec<u8>, String>>, String> {
        self.0.calls(to, data)
    }
    fn block(&self, tag: &str) -> Result<eth::BlockInfo, String> {
        self.0.block(tag)
    }
    fn block_by_hash(&self, hash: &str) -> Result<Option<eth::BlockInfo>, String> {
        self.0.block_by_hash(hash)
    }
    fn block_json_by_hash(&self, hash: &str) -> Result<Option<Value>, String> {
        self.0.block_json_by_hash(hash)
    }
    fn get_proof(&self, address: &[u8; 20], keys: &[[u8; 32]], block_number: u64) -> Result<Value, String> {
        self.0.get_proof(address, keys, block_number)
    }
    fn logs(&self, a: &[u8; 20], t: &[u8; 32], f: u64, to: u64) -> Result<Vec<Value>, String> {
        self.0.logs(a, t, f, to)
    }
    fn code_len(&self, a: &[u8; 20]) -> Result<usize, String> {
        self.0.code_len(a)
    }
    fn chain_id(&self) -> Result<u64, String> {
        self.0.chain_id()
    }
    fn history(&self, a: &[u8; 20]) -> Result<(u64, u128), String> {
        self.0.history(a)
    }
}

fn pct(used: &str, cap: &str) -> Value {
    match (units(used), units(cap)) {
        (Ok(u), Ok(c)) if c > 0 => Value::from(((u as f64 / c as f64) * 1000.0).round() / 10.0),
        _ => Value::Null,
    }
}

/// Global-cap units (USD with 6 decimals) as dollars.
fn usd(v: &Value) -> Value {
    v.as_str().and_then(|x| units(x).ok()).map_or(Value::Null, |n| Value::from(format!("${}", format_amount(n, 6))))
}

fn bps_text(fee: u128, denom: u128) -> String {
    if fee == 0 || denom == 0 {
        return "none".to_owned();
    }
    format!("{:.2}%", fee as f64 * 100.0 / denom as f64).replace(".00%", "%")
}

/// The registry reply from the three reads; any of them may be missing (`partial`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn shape_registry(
    d: &Deployment,
    lez: Option<&Value>,
    vault: Option<&Value>,
    attest: Option<&Value>,
    attest_problem: Option<&(bool, String, bool, Option<&'static str>)>,
    anchor_block: Option<&eth::BlockInfo>,
    anchor_block_transient: bool,
    finalized: Option<&eth::BlockInfo>,
    problems: &[String],
    problems_transient: bool,
    eth_source: &str,
    sequencer: &str,
) -> Value {
    // A computer clock set back would make an old light client look fresh: Ethereum's own time counts too.
    let now_s = (now_ms() / 1000).max(finalized.map_or(0, |f| f.timestamp));
    let mut tokens = Vec::new();
    for t in &d.tokens {
        let a = eth::addr_hex(&t.eth_token);
        let l = lez.and_then(|l| l["tokens"].as_array()?.iter().find(|x| x["eth_token"].as_str() == Some(&a)).cloned()).unwrap_or(Value::Null);
        let v = vault.and_then(|v| v["tokens"].as_array()?.iter().find(|x| x["eth_token"].as_str() == Some(&a)).cloned()).unwrap_or(Value::Null);
        let denoms: Vec<String> = v["denoms"]
            .as_array()
            .or(l["denoms"].as_array())
            .map(|x| x.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        let denom_rows: Vec<Value> = denoms
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let n = units(s).unwrap_or(0);
                let dep_fee = units(v["deposit_fees"][i].as_str().unwrap_or("0")).unwrap_or(0);
                let wd_fee = units(v["withdraw_fees"][i].as_str().unwrap_or("0")).unwrap_or(0);
                let menu_read = v["relay_fee_menu"].get(i).and_then(Value::as_array).is_some();
                let menu: Vec<Value> = v["relay_fee_menu"][i]
                    .as_array()
                    .map(|m| {
                        m.iter()
                            .filter_map(|x| x.as_str())
                            .map(|x| json!({ "value": x, "text": format_amount(units(x).unwrap_or(0), t.decimals), "pct": bps_text(units(x).unwrap_or(0), n) }))
                            .collect()
                    })
                    .unwrap_or_default();
                json!({
                    "index": i, "value": s, "text": format_amount(n, t.decimals),
                    "deposit_fee": dep_fee.to_string(), "deposit_fee_text": bps_text(dep_fee, n),
                    "withdraw_fee": wd_fee.to_string(), "withdraw_fee_text": bps_text(wd_fee, n),
                    "relay_fee_menu": menu,
                    "relay_fee_menu_read": menu_read,
                    "deposits": v["counters"][i]["deposits"], "lez_claims": l["claims"][i], "lez_burns": l["burns"][i],
                })
            })
            .collect();
        let cap = &v["cap"];
        tokens.push(json!({
            "symbol": t.symbol, "decimals": t.decimals, "eth_token": a, "definition": t.definition,
            "registered": v["registered"], "lez_registered": l["registered"],
            "denoms": denom_rows,
            "freeze": { "eth_deposits": v["deposits_frozen"], "eth_releases": v["releases_frozen"], "lez_mint": l["mint_frozen"], "lez_burn": l["burn_frozen"] },
            "caps": {
                "window_s": cap["window_s"],
                "deposit": { "cap": cap["deposit_cap"], "used": cap["deposit_used"], "cap_text": cap["deposit_cap"].as_str().map(|x| format_amount(units(x).unwrap_or(0), t.decimals)),
                             "used_text": cap["deposit_used"].as_str().map(|x| format_amount(units(x).unwrap_or(0), t.decimals)), "pct": pct(cap["deposit_used"].as_str().unwrap_or(""), cap["deposit_cap"].as_str().unwrap_or("")) },
                "release": { "cap": cap["release_cap"], "used": cap["release_used"], "cap_text": cap["release_cap"].as_str().map(|x| format_amount(units(x).unwrap_or(0), t.decimals)),
                             "used_text": cap["release_used"].as_str().map(|x| format_amount(units(x).unwrap_or(0), t.decimals)), "pct": pct(cap["release_used"].as_str().unwrap_or(""), cap["release_cap"].as_str().unwrap_or("")) },
            },
            "cap_weight": v["cap_weight"],
            "cap_weight_text": v["cap_weight"].as_str().and_then(|w| units(w).ok()).and_then(|w| w.checked_mul(10u128.pow(t.decimals as u32))).map(|x| format!("1 {} counts as ${} toward the global caps", t.symbol, format_amount(x / 1_000_000_000_000_000_000, 6))),
            "release_delay_s": v["release_delay_s"],
            "accrued_fees": v["accrued_fees"],
            "lez_claimed_value": l["claimed_value"], "lez_burned_value": l["burned_value"],
            "lez_claimed_text": l["claimed_value"].as_str().map(|x| format_amount(units(x).unwrap_or(0), t.decimals)),
        }));
    }
    let gc = vault.map(|v| v["global_cap"].clone()).unwrap_or(Value::Null);
    let sponsor = lez.and_then(|l| units(l["sponsor_amount"].as_str()?).ok());
    let float = lez.and_then(|l| units(l["float"].as_str()?).ok());
    let covers = match (sponsor, float) {
        (Some(s), Some(f)) if s > 0 => Value::from((f / s) as u64),
        _ => Value::Null,
    };
    let updater_text = if !d.lez_rpc.is_empty() && !config::is_loopback(&d.lez_rpc) {
        "The light client updates about every 4 h."
    } else {
        "On this test chain the light client is updated by hand."
    };
    let anchor_age = anchor_block.map_or(0, |b| now_s.saturating_sub(b.timestamp));
    let pace = attest.filter(|_| anchor_block.is_some()).map_or("ok", |a| guard::light_client_pace(a["finalized_slot"].as_u64(), a["next_committee_known"].as_bool(), anchor_age));
    let mut out = json!({
        "deployment": { "name": d.name, "label": d.label, "notes": d.notes, "chain_id": d.chain_id, "vault": util::checksum_address(&d.vault), "bridge_program": d.bridge_program, "cfg_id": d.cfg_id },
        "tokens": tokens,
        "lez": lez.map(|l| json!({
            "admin": l["admin"], "freezer": l["freezer"], "mint_frozen": l["mint_frozen"], "burn_frozen": l["burn_frozen"], "wound_down": l["wound_down"], "cfg_id": l["cfg_id"],
            "sponsor_amount": l["sponsor_amount"], "float": l["float"], "claims_float_covers": covers, "root_source": l["root_source"],
            "sponsor_text": sponsor.map(|s| format_amount(s, 0)), "float_text": float.map(|f| format_amount(f, 0)),
            "cfg_id_matches": l["cfg_id"].as_str().is_some_and(|c| c.eq_ignore_ascii_case(&d.cfg_id)),
        })).unwrap_or(Value::Null),
        "vault": vault.map(|v| json!({
            "deposit_count": v["deposit_count"], "deposit_root": v["deposit_root"], "exit_count": v["exit_count"],
            "deposits_frozen": v["deposits_frozen"], "releases_frozen": v["releases_frozen"],
            "reclaims_frozen": v["reclaims_frozen"], "admin_delay_s": v["admin_delay_s"],
            "global_cap": gc,
            "global_cap_text": { "deposit_used": usd(&gc["deposit_used"]), "deposit_cap": usd(&gc["deposit_cap"]), "release_used": usd(&gc["release_used"]), "release_cap": usd(&gc["release_cap"]) },
            "global_cap_pct": { "deposit": pct(gc["deposit_used"].as_str().unwrap_or(""), gc["deposit_cap"].as_str().unwrap_or("")),
                                "release": pct(gc["release_used"].as_str().unwrap_or(""), gc["release_cap"].as_str().unwrap_or("")) },
            "min_release_delay_s": v["min_release_delay_s"], "admin": v["admin"], "freezer": v["freezer"], "fee_recipient": v["fee_recipient"],
            "pending_admin": v["pending_admin"], "exits_possible": v["exits_possible"] == true && d.release != "never", "release_kind": d.release, "cfg_id": v["cfg_id"], "update_image_id": v["update_image_id"],
            "release_note": if d.release_note.is_empty() { Value::Null } else { Value::from(d.release_note.clone()) },
            "release_detail": if d.release_detail.is_empty() { Value::Null } else { Value::from(d.release_detail.clone()) },
            "cfg_id_matches": v["cfg_id"].as_str().is_some_and(|c| c.eq_ignore_ascii_case(&d.cfg_id)),
        })).unwrap_or(Value::Null),
        "attestation": attest.map(|a| json!({
            "program": a["program"], "instance": a["instance"], "network": a["network"], "chain_id": a["chain_id"], "updates": a["updates"],
            "min_participants": a["min_participants"], "finalized_slot": a["finalized_slot"],
            "anchor": a["latest_anchor"]["value"], "anchor_recorded": a["latest_anchor"]["recorded"],
            "anchor_block": anchor_block.map(|b| b.number), "anchor_time": anchor_block.map(|b| b.timestamp),
            "anchor_age_s": anchor_block.map(|b| now_s.saturating_sub(b.timestamp)),
            "anchor_age_text": anchor_block.map(|b| util::duration_text(now_s.saturating_sub(b.timestamp))),
            "behind_finalized_blocks": match (anchor_block, finalized) { (Some(a), Some(f)) => Value::from(f.number.saturating_sub(a.number)), _ => Value::Null },
            "pace": pace,
            "signers_change_in_s": anchor_block.and_then(|_| guard::signers_change_in_s(a["finalized_slot"].as_u64(), a["next_committee_known"].as_bool(), anchor_age)),
            "updater": match pace {
                "stopped" => "The light client has stopped until the people who run this bridge bring it up to date.".to_owned(),
                "late" => format!("The light client is late: it usually updates every 4 h, and the last time was {} ago.", util::duration_text(anchor_age)),
                _ => updater_text.to_owned(),
            },
        })).unwrap_or(Value::Null),
        "sources": { "ethereum": eth_source, "sequencer": sequencer, "lez_network": if config::is_loopback(sequencer) { "local sequencer".to_owned() } else if sequencer.starts_with(&d.network) { d.network.clone() } else { "remote sequencer".to_owned() } },
        "partial": !problems.is_empty(),
        "problems": problems,
        "problems_transient": !problems.is_empty() && problems_transient,
        "as_of": now_ms(),
    });
    if !d.attest_program.is_empty() {
        out["attestation_status"] = if attest.is_some() {
            json!({
                "checked": anchor_block.is_some(),
                "cli_missing": false,
                "anchor_block": anchor_block.map(|b| b.number),
                "update_cadence": "about every 4 h",
                "reason": if anchor_block.is_some() { Value::Null } else { Value::from("the light client's anchor block could not be read") },
                "transient": anchor_block.is_none() && anchor_block_transient,
                "outage_network": if anchor_block.is_none() && anchor_block_transient { Value::from("eth") } else { Value::Null },
            })
        } else {
            let (cli_missing, reason, transient, outage_network) = attest_problem
                .map(|(m, r, t, n)| (*m, r.clone(), *t, *n))
                .unwrap_or_else(|| (false, "the light client could not be read".to_owned(), false, None));
            json!({
                "checked": false,
                "cli_missing": cli_missing,
                "anchor_block": Value::Null,
                "update_cadence": "about every 4 h",
                "reason": reason,
                "transient": transient,
                "outage_network": outage_network,
            })
        };
    }
    out
}

/// A deposit's stage, timeline and anonymity set.
#[allow(clippy::too_many_arguments)]
/// Maximum allowed clock skew in the future for an Ethereum deposit block's timestamp (1 hour).
const MAX_DEPOSIT_TIME_FUTURE_S: u64 = 3_600;

/// Checks whether a deposit block's timestamp is plausible: non-zero, no earlier than the
/// vault's first deposit block (when provided), and no later than `now_s + 1 hour`.
pub(crate) fn valid_deposit_time(ts: u64, first_deposit_ts: Option<u64>, now_s: u64) -> bool {
    if ts == 0 || ts > now_s.saturating_add(MAX_DEPOSIT_TIME_FUTURE_S) {
        return false;
    }
    if let Some(min_ts) = first_deposit_ts {
        if min_ts == 0 || ts < min_ts {
            return false;
        }
    }
    true
}

fn deposit_status(
    d: &Value,
    ev: Option<&eth::DepositEvent>,
    events: &[eth::DepositEvent],
    own: &std::collections::HashSet<[u8; 32]>,
    claimed_by_others: u64,
    finalized: u64,
    anchor: Option<u64>,
    anchor_recorded: bool,
    attest_unavailable: Option<&str>,
    has_attest: bool,
    is_current: bool,
    dep_label: &str,
    jobs: &[Value],
    now_s: u64,
) -> Value {
    let mut v = public_view(d);
    let claim_job = jobs.iter().find(|j| j["subject"] == d["id"] && j["kind"] == "claim");
    let claimed = d["claimed"] == true || claim_job.is_some_and(|j| j["state"] == "done" && j["dry_run"] == false);
    v["denom_text"] = Value::from(d["denom"].as_str().and_then(|x| units(x).ok()).map(|n| format_amount(n, d["decimals"].as_u64().unwrap_or(18) as u8)).unwrap_or_default());
    v["has_attestation"] = Value::from(has_attest);
    let closed = d["deployment"].as_str().and_then(config::builtin).map(|b| b.closed).unwrap_or_default();
    let other_bridge_detail = if closed.is_empty() {
        format!("made on {dep_label}, which this app is not using now")
    } else {
        format!("made on {dep_label}, which is closed: {}", closed.trim_end_matches('.'))
    };
    let Some(e) = ev else {
        v["stage"] = Value::from("requested");
        v["stage_text"] = Value::from(if is_current {
            "Waiting for the deposit on Ethereum".to_owned()
        } else {
            format!("Waiting for the deposit on Ethereum ({other_bridge_detail})")
        });
        v["recent_others"] = Value::Null;
        v["guess"] = Value::Null;
        v["timeline"] = if is_current {
            json!([{ "step": "sent", "done": false, "label": "Send the deposit on Ethereum" }])
        } else {
            json!([{ "step": "sent", "done": false, "label": "Send the deposit on Ethereum", "detail": other_bridge_detail }])
        };
        return v;
    };
    let is_final = e.block <= finalized;
    let anchored = is_current && has_attest && anchor_recorded && anchor.is_some_and(|a| e.block <= a);
    let deposit_time = d["deposit_time"].as_u64().filter(|&t| valid_deposit_time(t, None, now_s));
    let claim_after = d["claim_after"].as_u64().filter(|&t| t > 0);
    let claim_early_override = d["claim_early"] == true;
    let same = |x: &&eth::DepositEvent| x.token == e.token && x.denom_index == e.denom_index;
    // Other people's deposits this one hides among: never our own, and one fewer for every claim
    // someone else already made (which deposit it was isn't public, so this never flatters).
    let set = (events
        .iter()
        .filter(|x| same(x) && !own.contains(&x.commitment) && if is_current && has_attest { anchor.is_some_and(|a| x.block <= a) } else { x.block <= finalized })
        .count() as u64)
        .saturating_sub(claimed_by_others);
    let after = events.iter().filter(|x| same(x) && x.leaf_index > e.leaf_index).count() as u64;
    // Deposits by others in the longest random wait before now: about these a claim made now could belong to.
    let recent = if finalized > 0 {
        let recent_from = finalized.saturating_sub(delay::CLAIM_DELAY_MAX_S / 12);
        Some(events.iter().filter(|x| same(x) && !own.contains(&x.commitment) && x.block > recent_from && x.block <= finalized).count() as u64)
    } else {
        None
    };
    let stage = if claimed {
        "claimed"
    } else if anchored && (claim_early_override || claim_after.is_some_and(|t| now_s >= t)) {
        "claimable"
    } else if anchored {
        "waiting"
    } else if is_final {
        "finalized"
    } else {
        "included"
    };
    v["stage"] = Value::from(stage);
    v["stage_text"] = Value::from(match stage {
        "claimed" => "Claimed".to_owned(),
        "claimable" => "Ready to claim".to_owned(),
        "waiting" => match claim_after {
            Some(t) => format!(
                "Waiting random privacy delay until {} (in {}). {}",
                delay::format_utc_time(t),
                util::duration_text(t.saturating_sub(now_s)),
                delay::CLAIM_DELAY_WHY
            ),
            None => format!("Waiting random privacy delay. {}", delay::CLAIM_DELAY_WHY),
        },
        "finalized" if !is_current => format!("Final on Ethereum; {other_bridge_detail}"),
        "finalized" if !has_attest => "Final on Ethereum; private claims need a bridge with an Ethereum attestation, and this one has none yet".to_owned(),
        "finalized" => match anchor {
            Some(a) if e.block <= a && !anchor_recorded => format!(
                "Final on Ethereum; the light client is at Ethereum block {} (its anchor is not recorded on Logos yet; it updates about every 4 h).",
                a
            ),
            Some(a) => format!("Final on Ethereum; waiting for the light client to pass Ethereum block {} (now at block {}; it updates about every 4 h).", e.block, a),
            None => {
                let why = attest_unavailable.unwrap_or(LIGHT_CLIENT_UNAVAILABLE);
                format!("Final on Ethereum; waiting for the light client to pass Ethereum block {} (it updates about every 4 h; {why}).", e.block)
            }
        },
        _ => "Included on Ethereum; waiting for finality (about 13 min)".to_owned(),
    });
    v["leaf_index"] = Value::from(e.leaf_index);
    v["block"] = Value::from(e.block);
    v["tx"] = Value::from(e.tx.clone());
    v["anonymity_set"] = Value::from(set);
    v["recent_others"] = recent.map_or(Value::Null, Value::from);
    v["guess"] = recent.map_or(Value::Null, privacy::guess);
    v["deposits_after"] = Value::from(after);
    v["claim_after"] = claim_after.map_or(Value::Null, Value::from);
    v["claim_early_override"] = Value::from(claim_early_override);
    if let Some(t) = claim_after {
        v["claim_delay"] = json!({
            "waiting": now_s < t,
            "ready_at": t,
            "remaining_s": t.saturating_sub(now_s),
            "why": delay::CLAIM_DELAY_WHY,
            "override_recorded": claim_early_override,
        });
    }
    v["claim_job"] = claim_job.map_or(Value::Null, |j| j["id"].clone());
    if is_current && has_attest {
        v["light_client"] = json!({
            "checked": anchor.is_some(),
            "anchor_block": anchor,
            "anchor_recorded": anchor.map(|_| anchor_recorded),
            "waiting_for_block": if anchored { Value::Null } else { Value::from(e.block) },
            "update_cadence": "about every 4 h",
            "reason": if anchor.is_some() { Value::Null } else { Value::from(attest_unavailable.unwrap_or(LIGHT_CLIENT_UNAVAILABLE)) },
        });
    }
    let anchor_step = if !is_current {
        json!({ "step": "anchored", "done": false, "label": "Other bridge deployment", "detail": other_bridge_detail })
    } else if has_attest {
        let detail = match (anchored, anchor) {
            (true, Some(a)) => format!("the light client passed Ethereum block {} (now at block {})", e.block, a),
            (true, None) => "the light client has a finalized anchor past this deposit".to_owned(),
            (false, Some(a)) if e.block <= a && !anchor_recorded => format!("the light client reached Ethereum block {}, waiting for its anchor to be recorded on Logos", a),
            (false, Some(a)) => format!("waiting for the light client to pass Ethereum block {} (now at block {}; it updates about every 4 h)", e.block, a),
            (false, None) => {
                let why = attest_unavailable.unwrap_or(LIGHT_CLIENT_UNAVAILABLE);
                format!("waiting for the light client to pass Ethereum block {} (it updates about every 4 h; {why})", e.block)
            }
        };
        json!({ "step": "anchored", "done": anchored, "label": "Anchor recorded on Logos", "detail": detail })
    } else {
        json!({ "step": "anchored", "done": false, "label": "Ethereum attestation on Logos", "detail": "private claims need a bridge with an Ethereum attestation, and this deployment has none yet" })
    };
    let finalized_set = events.iter().filter(|x| same(x) && x.block <= finalized).count() as u64;
    let suggested_detail = if is_current && has_attest && !anchored {
        if is_final {
            format!(
                "not under the anchor yet ({} of this amount finalized on Ethereum; {after} arrived after yours)",
                util::count(finalized_set, "deposit", "deposits")
            )
        } else {
            "waiting for finality on Ethereum and the anchor on Logos".to_owned()
        }
    } else {
        let set_label = if is_current && has_attest { "under the anchor" } else { "finalized" };
        format!("{} of this amount {set_label}; {after} arrived after yours", util::count(set, "other deposit", "other deposits"))
    };
    v["timeline"] = json!([
        { "step": "sent", "done": true, "label": "Included on Ethereum", "detail": format!("block {}", e.block), "at": deposit_time },
        { "step": "finalized", "done": is_final, "label": "Final on Ethereum", "detail": if is_final { "past the finalized checkpoint".to_owned() } else { "about 15 minutes after inclusion".to_owned() } },
        anchor_step,
        { "step": "suggested", "done": claim_early_override || claim_after.is_some_and(|t| now_s >= t), "label": if claim_early_override { "Random privacy delay skipped, by your choice" } else { "Random privacy delay" }, "at": claim_after,
          "detail": suggested_detail },
        { "step": "claimed", "done": claimed, "label": "Claimed on Logos" },
    ]);
    v
}

/// The holdings reply from the CLI's balances, per account, private first.
fn shape_holdings(d: &Deployment, b: &Value) -> Value {
    let mut accounts: Vec<Value> = Vec::new();
    let mut totals: Vec<(String, u8, u128)> = d.tokens.iter().map(|t| (t.symbol.clone(), t.decimals, 0u128)).collect();
    for h in b["holdings"].as_array().cloned().unwrap_or_default() {
        let Some(t) = d.tokens.iter().find(|t| h["definition"].as_str() == Some(&t.definition)) else { continue };
        let bal = units(h["balance"].as_str().unwrap_or("0")).unwrap_or(0);
        if let Some(x) = totals.iter_mut().find(|x| x.0 == t.symbol) {
            x.2 += bal;
        }
        let entry = json!({ "symbol": t.symbol, "balance": bal.to_string(), "balance_text": format_amount(bal, t.decimals) });
        let acct = h["account"].as_str().unwrap_or("").to_owned();
        match accounts.iter_mut().find(|a| a["account"] == acct.as_str()) {
            Some(a) => a["tokens"].as_array_mut().unwrap().push(entry),
            None => accounts.push(json!({ "account": acct, "kind": h["kind"], "tokens": [entry] })),
        }
    }
    accounts.sort_by_key(|a| if a["kind"] == "private" { 0 } else { 1 });
    json!({
        "accounts": accounts,
        "totals": totals.iter().map(|(s, dec, n)| json!({ "symbol": s, "balance": n.to_string(), "balance_text": format_amount(*n, *dec) })).collect::<Vec<_>>(),
        "synced_to": b["synced_to"],
    })
}

fn proving_note(cfg: &Config) -> Value {
    json!({
        "estimate_s": config::CLAIM_PROOF_ESTIMATE_S,
        "estimate_text": "about 11 minutes",
        "peak_mb": config::CLAIM_PROOF_PEAK_MB,
        "threads": 4,
        "min_ram_gb": config::MIN_RAM_GB,
        "measured_on": "Mac mini M4, 16 GB, 4 threads, CPU prover: 670.9 s, 9,403 MB peak (Logos block 4998)",
        "hardware_note": "A private claim is proved on this computer. Measured on a 16 GB Mac mini: about 11 minutes and 9.4 GB of memory at peak. Smaller computers are untested; close other large apps first, and keep Basecamp open until it finishes.",
        "enabled": cfg.proving_enabled,
    })
}

/// The first words of a redeem's `blocked` line for a vault that can't pay out: the deployment's
/// own `release_note` (v3: its outbound state deployed at zero), else the placeholder-image words.
fn no_release_line(d: &Deployment) -> String {
    if d.release == "never" && !d.release_note.is_empty() {
        d.release_note.clone()
    } else {
        "This vault can never release: its outbound proof image is a placeholder (demo deployment), and the outbound proof (G2) is not built.".to_owned()
    }
}

/// What the apps say about releasing on this deployment's vault (`release`, exits, the registry).
fn release_unavailable(exits_possible: bool, d: &Deployment) -> Value {
    if d.release == "never" && !d.release_note.is_empty() {
        return json!({
            "available": false,
            "reason": d.release_note,
            "vault_note": d.release_note,
            "detail": d.release_detail,
            "what_happens_next": "A burn on this vault can't be paid out on Ethereum: withdrawals come with the next vault.",
        });
    }
    // A vault that releases by proof (v4): its own words, and what has to happen before a payout.
    if d.release == "proof" && exits_possible && !d.release_note.is_empty() {
        return json!({
            "available": false,
            "reason": d.release_note,
            "vault_note": d.release_note,
            "detail": d.release_detail,
            "what_happens_next": "First a proved update records your burn's exit on Ethereum (the bridge operator sends it). Then the release needs its own proof, which this app doesn't make yet. After the vault's delay, anyone can send it, and the vault pays the recipient you fixed when burning.",
        });
    }
    if d.release == "operator" && exits_possible {
        return json!({
            "available": false,
            "reason": "This vault releases on the bridge operator's attestation: the operator's attestor key signs each release (an operator-attested demo; no zk proof is checked on Ethereum). This app can't release by itself, and no signing service runs yet: ask the operator.",
            "vault_note": "Operator-attested demo vault: not trustless. Releases happen within the vault's caps and after its release delay.",
            "what_happens_next": "Once the operator signs, the vault records the exit; after the release delay, anyone (you or a relayer, paid the fee you chose) releases it to the recipient you fixed when burning.",
        });
    }
    json!({
        "available": false,
        "reason": "Releasing on Ethereum needs the outbound proof (G2), which proves Logos burns to the vault. It is not built yet, so no exit can be released today.",
        "vault_note": if exits_possible { Value::Null } else { Value::from("This deployment's vault is a demo whose outbound image is a placeholder: it can never release, even after G2 exists. A new vault version is needed.") },
        "what_happens_next": "Once G2 runs, the vault records exit roots; after the release delay, anyone (you or a relayer, paid the fee you chose) proves your exit and the vault pays the recipient you fixed when burning.",
    })
}

pub(crate) fn sepolia_fallbacks(chain_id: u64, url: &str) -> Vec<String> {
    if chain_id == 11_155_111 && url == config::DEFAULT_SEPOLIA_RPC {
        config::SEPOLIA_FALLBACK_RPCS.iter().map(|u| (*u).to_owned()).collect()
    } else {
        Vec::new()
    }
}

fn options(text: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_str(text).map_err(|e| format!("options are not JSON: {e}"))?;
    if !v.is_object() {
        return Err("options must be a JSON object".to_owned());
    }
    Ok(v)
}

fn wallet_request_inner(request_id: &str) -> Result<Value, String> {
    // Polled by the screen: asked once, the next poll is the retry.
    let r = wallet::names_once("request_status", json!([request_id.trim()])).map_err(|f| f.text())?;
    let failed_check = matches!(r["check"].as_str(), Some("failed" | "refused"));
    Ok(json!({
        "request": r["request"], "kind": r["kind"], "state": r["state"], "check": r["check"], "phase": r["phase"], "tx": r["tx"],
        "accounts": r["accounts"],
        "error": if failed_check { Value::from("The Names Wallet's check stopped this call. Open the Names app to see why.") } else { r["error"].clone() },
    }))
}

impl LezBridgeModule for Bridge {
    fn config(&mut self) -> String {
        if let Err(e) = Config::load_strict(&self.data) {
            return reply(Err(e));
        }
        self.clear_eth_proxy_cache();
        let cli = self.cli();
        let (cli_ok, why) = match cli.as_ref().map_err(|e| e.clone()).and_then(|c| c.check()) {
            Ok(()) => (true, Value::Null),
            Err(e) => (false, Value::from(e)),
        };
        let mut v = self.cfg.to_json();
        v["module_version"] = Value::from(MODULE_VERSION);
        v["helper_here"] = Value::from(self.helper_here());
        v["settle_in_use"] = json!(self.payout_url(self.deployment()));
        v["data_dir"] = Value::from(self.data.display().to_string());
        v["fixtures"] = self.fixtures.as_ref().map_or(Value::Null, |f| Value::from(f.display().to_string()));
        v["ready"] = json!({ "cli": cli_ok, "why": why, "json_cli": cli.ok().filter(|_| cli_ok).map(|c| c.json_mode()) });
        // What this module can do, for a host that must tell an older one apart ("Method not
        // found" is the other way to learn it), and the words a host shows before it asks.
        v["features"] = json!(FEATURES);
        v["scaffold"] = Value::from(SCAFFOLD_LINE);
        v["build"] = build_info();
        // `release`: the vault's own words about paying out (v3: it can't; v4: by proof, not yet), or null.
        let d = &self.cfg.deployment;
        let release_notice = if d.release_note.is_empty() { Value::Null } else { json!({ "text": d.release_note, "detail": d.release_detail }) };
        v["notices"] = json!({ "not_private": relayed::not_private_notice(None), "release": release_notice });
        // The deployment names its LEZ network ("LEZ 0.4 · bridge test network"); a local
        // developer sequencer is said as such.
        let d = &self.cfg.deployment;
        v["lez_network"] = Value::from(if !d.lez_rpc.is_empty() && !config::is_loopback(&d.lez_rpc) {
            d.network.clone()
        } else if config::is_loopback(&self.cfg.sequencer) {
            "local sequencer".to_owned()
        } else {
            "remote sequencer".to_owned()
        });
        reply(Ok(v))
    }

    fn set_eth_rpc(&mut self, chain_id: String, url: String) -> String {
        reply((|| {
            let c: u64 = chain_id.trim().parse().map_err(|_| "chain id must be a number, e.g. 11155111")?;
            let u = config::check_url(&url, "Ethereum RPC")?;
            self.cfg.eth_rpc.retain(|(x, _)| *x != c);
            self.cfg.eth_rpc.push((c, u.clone()));
            self.registry_cache = None;
            self.relayed.log_reader.clear_chain(c);
            self.relayed.log_cache = None;
            self.clear_gate_caches_for_chain(c);
            if let Ok(mut h) = self.relayed.header_rlp_cache.lock() {
                h.retain(|(ch, _), _| *ch != c);
            }
            eth::clear_vault_caches_for_chain(&self.data, c);
            self.save()?;
            // Say at once whether it answers, and for which chain.
            let check = JsonRpc::new(&u).chain_id();
            Ok(json!({ "chain_id": c, "url": u, "answers": check.is_ok(), "chain_matches": check.as_ref().ok().map(|x| *x == c), "problem": check.err() }))
        })())
    }

    fn set_eth_proof_rpc(&mut self, chain_id: String, url: String) -> String {
        reply((|| {
            let c: u64 = chain_id.trim().parse().map_err(|_| "chain id must be a number")?;
            let u = config::check_url(&url, "Ethereum RPC")?;
            if c == 11_155_111 && Config::is_publicnode_rpc(&u) {
                return Err("PublicNode prunes old state and cannot serve eth_getProof for claims; use https://sepolia.rpc.thirdweb.com or another archive RPC".to_owned());
            }
            self.cfg.eth_proof_rpc.retain(|(x, _)| *x != c);
            self.cfg.eth_proof_rpc.push((c, u.clone()));
            if let Ok(mut p) = self.relayed.proof_cache.lock() {
                p.retain(|(ch, _, _, _), _| *ch != c);
            }
            self.save()?;
            Ok(json!({ "chain_id": c, "url": u }))
        })())
    }

    fn set_eth_source(&mut self, source: String) -> String {
        reply((|| {
            let s = source.trim();
            if !matches!(s, "rpc" | "logos_module") {
                return Err("the Ethereum source is rpc or logos_module".to_owned());
            }
            self.cfg.eth_source = s.to_owned();
            self.registry_cache = None;
            self.clear_eth_proxy_cache();
            if s == "logos_module" {
                self.relayed.eth_module_init.reset();
            }
            self.relayed.log_cache = None;
            eth::clear_all_vault_caches(&self.data);
            self.relayed.backoff.clear_all();
            self.relayed.log_reader.span_by_chain.clear();
            self.relayed.log_reader.span_by_provider.clear();
            self.relayed.log_reader.tail_by_vault.clear();
            if let Ok(mut g) = self.relayed.gate_cache.lock() {
                g.clear();
            }
            if let Ok(mut g) = self.relayed.gate_state_cache.lock() {
                g.clear();
            }
            if let Ok(mut h) = self.relayed.header_rlp_cache.lock() {
                h.clear();
            }
            if let Ok(mut p) = self.relayed.proof_cache.lock() {
                p.clear();
            }
            self.save()?;
            Ok(json!({ "eth_source": s, "note": Value::Null }))
        })())
    }

    fn eth_module_status(&mut self) -> String {
        if let Some(f) = self.fixture("eth_module_status") {
            return f;
        }
        let chain_id = self.cfg.deployment.chain_id;
        let transport = self.eth_module_transport();
        let status = eth::probe_eth_module_status_with_init(
            transport.as_ref(),
            &self.relayed.eth_module_init,
            chain_id,
        );
        let vp = match (status.verified_proxy_mode.as_deref(), status.verified_proxy_usable) {
            (Some("required"), true) => eth::VerifiedProxyState::On,
            (Some("required"), false) => eth::VerifiedProxyState::RequiredNotReady,
            (Some("off"), _) => eth::VerifiedProxyState::Off,
            (_, true) => eth::VerifiedProxyState::On,
            _ => eth::VerifiedProxyState::Unknown,
        };
        if status.loaded && (status.verified_proxy_mode.is_some() || status.verified_proxy.is_some()) {
            let epoch = self.relayed.eth_module_init.epoch();
            if let Ok(mut cache) = self.relayed.eth_proxy_cache.lock() {
                cache.insert(chain_id, (epoch, vp));
            }
        } else if !status.loaded {
            self.clear_eth_proxy_cache();
        }
        reply(Ok(status.to_json()))
    }

    fn set_sequencer(&mut self, url: String) -> String {
        reply((|| {
            let u = config::check_url(&url, "sequencer")?;
            self.cfg.sequencer = u.clone();
            self.registry_cache = None;
            let _ = std::fs::remove_file(self.data.join("holdings.json"));
            self.save()?;
            Ok(json!({ "sequencer": u, "loopback": config::is_loopback(&u),
                       "note": if config::is_loopback(&u) { Value::Null } else { Value::from("reads that need the wallet stay off until the CLI accepts a non-local sequencer") } }))
        })())
    }

    fn set_cli(&mut self, program: String, wallet_dir: String) -> String {
        reply((|| {
            let p = PathBuf::from(program.trim());
            let w = PathBuf::from(wallet_dir.trim());
            if !p.is_absolute() || !w.is_absolute() {
                return Err("give absolute paths for the program and the wallet folder".to_owned());
            }
            if !cli::is_executable(&p) {
                return Err(format!("there is no program at {}", p.display()));
            }
            if !w.join("storage.json").exists() {
                return Err(format!("{} holds no Logos wallet (no storage.json)", w.display()));
            }
            self.cfg.cli = Some(p.display().to_string());
            self.cfg.wallet_dir = Some(w.display().to_string());
            self.registry_cache = None;
            let _ = std::fs::remove_file(self.data.join("holdings.json"));
            self.save()?;
            Ok(json!({ "cli": self.cfg.cli, "wallet_dir": self.cfg.wallet_dir }))
        })())
    }

    fn use_deployment(&mut self, source: String) -> String {
        reply((|| {
            let s = source.trim();
            let d = if let Some(d) = config::builtin(s).or_else(|| self.added_deployment(s)) {
                d
            } else if s.starts_with('{') {
                Deployment::from_json(&serde_json::from_str(s).map_err(|e| format!("not JSON: {e}"))?)?
            } else {
                Deployment::from_json(&util::read_json(Path::new(s)).ok_or_else(|| format!("{s} is not a readable deployment JSON file"))?)?
            };
            self.cfg.deployment = d;
            self.registry_cache = None;
            self.clear_eth_proxy_cache();
            self.save()?;
            Ok(self.cfg.deployment.to_json())
        })())
    }

    fn bridges(&mut self) -> String {
        reply(self.bridges_now())
    }

    fn bridge_code(&mut self, id: String) -> String {
        reply(self.bridge_code_now(&id))
    }

    fn bridge_check(&mut self, code: String) -> String {
        reply(Ok(self.bridge_check_now(&code)))
    }

    fn bridge_add(&mut self, code: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.bridge_add_now(&code, &o)))
    }

    fn bridge_use(&mut self, id: String) -> String {
        self.clear_eth_proxy_cache();
        reply(self.bridge_use_now(&id))
    }

    fn bridge_remove(&mut self, id: String) -> String {
        reply(self.bridge_remove_now(&id))
    }

    fn send_back_recipients(&mut self, account: String) -> String {
        reply(self.send_back_recipients_now(&account))
    }

    fn send_back_forget(&mut self, account: String, address: String) -> String {
        reply(self.send_back_forget_now(&account, &address))
    }

    fn address_book_list(&mut self) -> String {
        reply(self.address_book_list_now())
    }

    fn address_book_save(&mut self, address: String, nickname: String) -> String {
        reply(self.address_book_save_now(&address, &nickname))
    }

    fn address_book_remove(&mut self, address: String) -> String {
        reply(self.address_book_remove_now(&address))
    }

    fn receive_remove(&mut self, id: String) -> String {
        reply(self.receive_remove_now(&id))
    }

    fn send_back_remove(&mut self, id: String) -> String {
        reply(self.send_back_remove_now(&id))
    }

    fn receive_claim_plan(&mut self, id: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.receive_claim_plan_now(id.trim(), &o)))
    }

    fn send_back_fee_menu(&mut self, token: String, denom_index: String) -> String {
        reply(self.send_back_fee_menu_now(&token, &denom_index))
    }

    fn send_back_plan_with(&mut self, token: String, denom_index: String, account: String, code: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.send_back_plan_with_now(&token, &denom_index, &account, &code, &o)))
    }

    fn send_back_witness(&mut self, id: String) -> String {
        reply(self.send_back_witness_now(id.trim()))
    }

    fn send_back_prove_with(&mut self, id: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.send_back_prove_with_now(id.trim(), &o)))
    }

    fn release_relayer_info(&mut self, _url: String) -> String {
        reply(Ok(json!({ "available": false, "reason": sendback::NO_RELAYER })))
    }

    fn release_relayer_hand(&mut self, _id: String, _url: String) -> String {
        reply(Err(sendback::NO_RELAYER.to_owned()))
    }

    fn release_relayer_daemon(&mut self, _action: String, _options_json: String) -> String {
        reply(Err(sendback::NO_RELAYER.to_owned()))
    }

    fn set_fixtures(&mut self, dir: String) -> String {
        reply((|| {
            let d = dir.trim();
            let path = self.data.join("fixtures.json");
            if d.is_empty() {
                self.fixtures = None;
                let _ = std::fs::remove_file(&path);
                return Ok(json!({ "fixtures": null }));
            }
            let p = PathBuf::from(d);
            if !p.join("registry.json").exists() {
                return Err(format!("{d} holds no recorded replies (registry.json)"));
            }
            util::write_private(&path, json!({ "dir": d }).to_string().as_bytes()).map_err(|e| e.to_string())?;
            self.fixtures = Some(p);
            Ok(json!({ "fixtures": d }))
        })())
    }

    fn registry(&mut self) -> String {
        if let Some(f) = self.fixture("registry") {
            return f;
        }
        reply(self.registry_and_helper())
    }

    fn registry_refresh(&mut self) -> String {
        if self.registry_cache.as_ref().is_some_and(|(at, _)| now_ms().saturating_sub(*at) >= 2_000) {
            self.registry_cache = None;
            // The gate's kept state too: made old, not forgotten (an outage may still show it).
            if let Ok(mut g) = self.relayed.gate_state_cache.lock() {
                g.values_mut().for_each(|(at, _)| *at = 0);
            }
        }
        self.registry()
    }

    fn plan_deposit(&mut self, token: String, amount: String) -> String {
        if let Some(f) = self.fixture("plan_deposit") {
            return f;
        }
        reply((|| {
            let (t, row) = self.token_info(&token)?;
            let value = util::parse_amount(&amount, t.decimals)?;
            let denoms: Vec<u128> = row["denoms"].as_array().unwrap().iter().filter_map(|x| units(x["value"].as_str()?).ok()).collect();
            let mut fees: Vec<u128> = row["denoms"].as_array().unwrap().iter().map(|x| units(x["deposit_fee"].as_str().unwrap_or("0")).unwrap_or(0)).collect();
            let desk_addr = {
                let s = self.deployment().desk.clone();
                if s.is_empty() { None } else { util::eth_address(&s).ok() }
            };
            let mut desk_fee_note: Option<String> = None;
            if let Some(desk) = desk_addr {
                let mut quoted = Vec::with_capacity(denoms.len());
                let ok_all = if let Ok(eth) = self.eth() {
                    denoms.iter().enumerate().all(|(i, _)| {
                        match eth.call(&desk, &vault::desk_quote_calldata(&t.eth_token, i as u32)).and_then(|q| {
                            let w = eth::Words(&q);
                            let vf = units(&w.dec(1)?)?;
                            let bf = units(&w.dec(2)?)?;
                            Ok(vf.saturating_add(bf))
                        }) {
                            Ok(f) => {
                                quoted.push(f);
                                true
                            }
                            Err(_) => false,
                        }
                    })
                } else {
                    false
                };
                if ok_all && quoted.len() == fees.len() {
                    fees = quoted;
                } else {
                    let bps = self
                        .eth()
                        .ok()
                        .and_then(|eth| eth.call(&desk, &eth::calldata("feeBps()", &[])).ok())
                        .and_then(|raw| eth::Words(&raw).u64(0).ok());
                    desk_fee_note = Some(match bps {
                        Some(b) => format!(
                            "The deposit desk's bridge fee ({}%) could not be quoted now; you also send it on Ethereum.",
                            util::format_amount(u128::from(b), 2)
                        ),
                        None => "The deposit desk's bridge fee could not be quoted now; you also send it on Ethereum.".to_owned(),
                    });
                }
            }
            // Others only: without this computer's own deposits, and one fewer per claim already made.
            let kept = self.store().load()?["deposits"].as_array().cloned().unwrap_or_default();
            let mine = |i: u64| kept.iter().filter(|k| k["symbol"] == t.symbol.as_str() && k["denom_index"] == i && (k["deposit_time"].is_u64() || k["receive"]["block"].is_u64()) && k["claimed"] != true).count() as u64;
            let sets: Vec<u64> = row["denoms"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(i, x)| x["deposits"].as_u64().unwrap_or(0).saturating_sub(x["lez_claims"].as_u64().unwrap_or(0)).saturating_sub(mine(i as u64)))
                .collect();
            let mut p = plan::deposit_plan(&t.symbol, t.decimals, value, &denoms, &fees, &sets, &plan::random_jitter(plan::MAX_PIECES as usize))?;
            if let Some(note) = desk_fee_note {
                if let Some(w) = p["warnings"].as_array_mut() {
                    w.push(Value::from(note));
                }
            }
            if let Some(why) = self.deposit_refusal(&row)? {
                p["blocked"] = Value::from(why);
            }
            p["privacy"] = privacy::report(&json!({ "flow": "deposit" }))?;
            Ok(p)
        })())
    }

    fn make_deposit_request(&mut self, token: String, denom_index: String, account: String) -> String {
        if let Some(f) = self.fixture("make_deposit_request") {
            return f;
        }
        if self.names_mode() {
            return reply(self.names_deposit_request(&token, &denom_index, &account));
        }
        reply(self.deposit_request_now(&token, &denom_index, &account, false))
    }

    fn make_public_deposit_request(&mut self, token: String, denom_index: String, account: String, confirm_weaker: String) -> String {
        if let Some(f) = self.fixture("make_deposit_request") {
            return f;
        }
        if confirm_weaker.trim() != "true" {
            return reply(Err(privacy::require_confirmation(&json!({ "flow": "deposit", "public_account": true })).unwrap_err()));
        }
        if self.names_mode() {
            // A public account the Names Wallet gave this app: its values come from that account's
            // key, its claim is the relayed public claim (no proof).
            let written = format!("Public/{}", account.trim().trim_start_matches("Public/").trim_start_matches("Private/"));
            return reply(self.names_deposit_request(&token, &denom_index, &written));
        }
        reply(self.deposit_request_now(&token, &denom_index, &account, true))
    }


    fn import_deposit(&mut self, deposit_json: String) -> String {
        reply((|| {
            let v = options(&deposit_json)?;
            let secret = v["secret"].as_str().ok_or("give the deposit's secret")?;
            util::hex32(secret)?;
            let (t, row) = self.token_info(v["token"].as_str().ok_or("give the token")?)?;
            let i = v["denom_index"].as_u64().or_else(|| v["denom_index"].as_str().and_then(|s| s.parse().ok())).ok_or("give denom_index")? as usize;
            let denom = units(row["denoms"][i]["value"].as_str().ok_or("no such denomination")?)?;
            let acct = v["account"].as_str().ok_or("give the Logos account")?.trim_start_matches("Private/").trim_start_matches("Public/").to_owned();
            util::lez_account(&acct)?;
            let cli = self.wallet_cli()?;
            let kind = if self.names_mode() {
                if self.granted().map(|(_, a)| a.iter().any(|x| x["account"] == acct.as_str() && x["kind"] == "private")).unwrap_or(false) { "private".to_owned() } else { "unknown".to_owned() }
            } else {
                cli.accounts()
                    .ok()
                    .and_then(|a| a["accounts"].as_array()?.iter().find(|x| x["account"] == acct.as_str()).and_then(|x| x["kind"].as_str().map(str::to_owned)))
                    .unwrap_or_else(|| "unknown".to_owned())
            };
            let dep = self.deployment().clone();
            let c = cli.commitment(secret, &acct, &eth::addr_hex(&t.eth_token), &denom.to_string(), &dep.cfg_id)?;
            let mut d = store::new_deposit(&eth::addr_hex(&t.eth_token), &t.symbol, i as u32, denom, &acct, &kind, &c, secret, "imported");
            if let Some(o) = d.as_object_mut() {
                o.insert("chain_id".into(), Value::from(dep.chain_id));
                o.insert("vault".into(), Value::from(eth::addr_hex(&dep.vault)));
                o.insert("deployment".into(), Value::from(dep.name));
            }
            let id = d["id"].as_str().unwrap_or_default().to_owned();
            if let Some(mut existing) = self.store().find_deposit(&id)? {
                let was_claimed = existing["claimed"] == true;
                if let (Some(dst), Some(src)) = (existing.as_object_mut(), d.as_object()) {
                    for (k, v) in src {
                        if k == "claimed" && was_claimed {
                            continue;
                        }
                        dst.insert(k.clone(), v.clone());
                    }
                }
                self.store().put_deposit(existing)?;
            } else {
                self.store().put_deposit(d)?;
            }
            let stored = self.store().deposit(&id)?;
            Ok(public_view(&stored))
        })())
    }

    fn deposits(&mut self) -> String {
        if let Some(f) = self.fixture("deposits") {
            return f;
        }
        reply(self.deposits_now())
    }

    fn claim_plan(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("claim_plan") {
            return f;
        }
        if self.names_mode() {
            return reply(self.names_claim_plan(id.trim()));
        }
        reply(self.claim_plan_now(id.trim()))
    }

    fn claim(&mut self, id: String, options_json: String) -> String {
        if let Some(f) = self.fixture("claim") {
            return f;
        }
        if self.names_mode() {
            return reply(options(&options_json).and_then(|o| self.names_claim(id.trim(), &o)));
        }
        reply(options(&options_json).and_then(|o| self.claim_now(id.trim(), &o)))
    }

    fn jobs(&mut self) -> String {
        if let Some(f) = self.fixture("jobs") {
            return f;
        }
        reply(self.all_jobs().map(|j| json!({ "jobs": j })))
    }

    fn job(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("job") {
            return f;
        }
        if id.trim().starts_with("wr-") {
            return reply(self.wallet_job(id.trim()));
        }
        reply(self.cli_job_state(id.trim()))
    }

    fn pause_job(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("pause_job") {
            return f;
        }
        if id.trim().starts_with("wr-") {
            return reply(Err("your Names Wallet runs this; pausing it is up to the Names app".to_owned()));
        }
        reply(self.runner().pause(id.trim()))
    }

    fn resume_job(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("resume_job") {
            return f;
        }
        if id.trim().starts_with("wr-") {
            return reply(Err("your Names Wallet runs this; resuming it is up to the Names app".to_owned()));
        }
        reply(self.runner().resume(id.trim()))
    }

    fn cancel_job(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("cancel_job") {
            return f;
        }
        if id.trim().starts_with("wr-") {
            return reply(self.cancel_wallet_job(id.trim()));
        }
        reply(self.runner().cancel(id.trim()))
    }

    fn holdings(&mut self) -> String {
        if let Some(f) = self.fixture("holdings") {
            return f;
        }
        if self.names_mode() {
            return reply(Ok(json!({
                "accounts": [], "totals": [], "wallet": "names",
                "note": "Your Names Wallet holds your bridged tokens, if any: the Names app lists them under Bridged tokens once you approve them as a token source.",
            })));
        }
        reply(self.holdings_now())
    }

    fn accounts(&mut self) -> String {
        if let Some(f) = self.fixture("accounts") {
            return f;
        }
        if self.names_mode() {
            return reply((|| {
                let (connected, list) = self.granted()?;
                let list: Vec<Value> = list.into_iter().map(|a| json!({ "account": a["account"], "kind": a["kind"], "path": "", "label": null })).collect();
                Ok(json!({ "accounts": list, "connected": connected, "wallet": "names",
                           "suggested": list.iter().find(|x| x["kind"] == "private").map(|x| x["account"].clone()) }))
            })());
        }
        reply((|| {
            let a = self.wallet_cli()?.accounts()?;
            let mut list = a["accounts"].as_array().cloned().unwrap_or_default();
            // Private first: the private path is the pre-selected one (Usability #6).
            list.sort_by_key(|x| if x["kind"] == "private" { 0 } else { 1 });
            Ok(json!({ "accounts": list, "suggested": list.iter().find(|x| x["kind"] == "private").map(|x| x["account"].clone()) }))
        })())
    }

    fn lez_blocks_status(&mut self) -> String {
        if let Some(f) = self.fixture("lez_blocks_status") {
            return f;
        }
        reply(self.lez_blocks_status_now())
    }

    fn plan_redeem(&mut self, token: String, amount: String, eth_to: String, relay_fee_index: String) -> String {
        if let Some(f) = self.fixture("plan_redeem") {
            return f;
        }
        if self.names_mode() {
            return reply(self.names_plan_redeem(&token, &amount, &eth_to, &relay_fee_index));
        }
        reply(self.plan_redeem_now(&token, &amount, &eth_to, &relay_fee_index))
    }

    fn redeem(&mut self, plan_id: String, options_json: String) -> String {
        if let Some(f) = self.fixture("redeem") {
            return f;
        }
        if self.names_mode() {
            return reply(options(&options_json).and_then(|o| self.names_redeem(plan_id.trim(), &o)));
        }
        reply(options(&options_json).and_then(|o| self.redeem_now(plan_id.trim(), &o)))
    }

    fn exits(&mut self) -> String {
        if let Some(f) = self.fixture("exits") {
            return f;
        }
        reply(self.exits_now())
    }

    fn release(&mut self, exit_id: String, relayer_json: String) -> String {
        if let Some(f) = self.fixture("release") {
            return f;
        }
        reply((|| {
            let eid = exit_id.trim();
            let opts = options(&relayer_json)?;
            let now_s = delay::now_s();
            // 1. Send-back exit (`sb-…`): enforce its random release delay and record confirmed overrides.
            if let Ok(mut sb) = self.sb_get_pub(eid) {
                if sb["stage"] == "released" || (sb["settle_id"].is_string() && sb["settle_failed"] != true) {
                    return self.send_back_status_now(eid);
                }
                let rel_at = sb["releasable_at"].as_u64().unwrap_or(0);
                if rel_at == 0 && sb["root"].is_string() {
                    return Err(sendback::VAULT_ROOT_UNKNOWN_WAIT_TEXT.to_owned());
                }
                let (st, changed) = delay::ensure_exit_release_after(&mut sb, rel_at, now_s)?;
                if changed {
                    self.sb_put_pub(&sb)?;
                }
                if !st.early_override && delay::check_release_gate(&st, &opts, now_s)? {
                    delay::record_exit_release_early(&mut sb, now_s);
                    self.sb_put_pub(&sb)?;
                }
                if sb["seal"].is_string() && sb["releasable_at"].as_u64().is_some_and(|a| a > 0 && now_s >= a) {
                    return self.send_back_release_code_now(eid);
                }
                return Ok(self.sb_view_pub(&sb));
            }
            // 2. Stored redemption piece (`<plan_id>-<k>`): learn its exit root / `releasable_at`
            //    when possible and apply the same delay rule as send-backs. While `releasable_at`
            //    is unknown, return `release_unavailable` (never trapping the user in an error).
            let mut plan_exits_possible: Option<bool> = None;
            if let Some((plan_id, idx_str)) = eid.rsplit_once('-') {
                if let Ok(k) = idx_str.parse::<usize>() {
                    let mut all = self.store().load()?;
                    let d = self.deployment().clone();
                    let mut updates_cache = None;
                    let mut piece_changed = false;
                    let mut found = None;
                    if let Some(plan) = all["redeems"].as_array_mut().and_then(|l| l.iter_mut().find(|r| r["id"] == plan_id)) {
                        let exits_possible = plan["exits_possible"] == true;
                        plan_exits_possible = Some(exits_possible);
                        let eth_token = plan["eth_token"].as_str().map(str::to_owned);
                        if let Some(piece) = plan["pieces"].as_array_mut().and_then(|ps| ps.get_mut(k)) {
                            if exits_possible {
                                let burned = piece["burned"] == true;
                                piece_changed |= self.lookup_piece_releasable_at(&d, &mut updates_cache, eth_token.as_deref(), piece, burned, now_s);
                                if let Some(rel_at) = piece["releasable_at"].as_u64().filter(|&t| t > 0) {
                                    let (st, changed) = delay::ensure_exit_release_after(piece, rel_at, now_s)?;
                                    piece_changed |= changed;
                                    found = Some(st);
                                }
                            }
                        }
                    }
                    if piece_changed {
                        self.store().save(&all)?;
                    }
                    if let Some(mut st) = found {
                        if !st.early_override && delay::check_release_gate(&st, &opts, now_s)? {
                            if let Some(piece) = all["redeems"]
                                .as_array_mut()
                                .and_then(|l| l.iter_mut().find(|r| r["id"] == plan_id))
                                .and_then(|plan| plan["pieces"].as_array_mut())
                                .and_then(|ps| ps.get_mut(k))
                            {
                                delay::record_exit_release_early(piece, now_s);
                            }
                            st.early_override = true;
                            st.early_override_at = Some(now_s);
                            self.store().save(&all)?;
                        }
                        let possible = self
                            .registry_cache
                            .as_ref()
                            .map(|(_, r)| r["vault"]["exits_possible"] == true)
                            .unwrap_or(plan_exits_possible.unwrap_or(false));
                        let mut v = release_unavailable(possible, &self.cfg.deployment);
                        v["exit_id"] = Value::from(eid);
                        v["relayer"] = opts;
                        v["release_after"] = Value::from(st.ready_at);
                        v["release_delay"] = st.to_release_json(now_s);
                        let mut choices = json!({ "flow": "redeem" });
                        if st.early_override {
                            choices["claim_early"] = Value::from(true);
                        }
                        v["privacy"] = privacy::report(&choices)?;
                        return Ok(v);
                    }
                }
            }
            let possible = self
                .registry_cache
                .as_ref()
                .map(|(_, r)| r["vault"]["exits_possible"] == true)
                .unwrap_or(plan_exits_possible.unwrap_or(false));
            let mut v = release_unavailable(possible, &self.cfg.deployment);
            v["exit_id"] = Value::from(eid);
            v["relayer"] = opts;
            Ok(v)
        })())
    }

    fn exit_follow(&mut self, exit_id: String) -> String {
        if let Some(f) = self.fixture("exit_follow") {
            return f;
        }
        reply(self.exit_follow_now(&exit_id))
    }

    fn arrival_seen(&mut self, exit_id: String) -> String {
        if let Some(f) = self.fixture("arrival_seen") {
            return f;
        }
        reply(self.arrival_seen_now(exit_id.trim()))
    }

    fn recover(&mut self, account: String, gap_limit: String) -> String {
        if let Some(f) = self.fixture("recover") {
            return f;
        }
        reply((|| {
            let acct = account.trim().trim_start_matches("Private/").trim_start_matches("Public/").to_owned();
            let gap: u64 = gap_limit.trim().parse().map_err(|_| "gap limit must be a number, e.g. 20")?;
            if !(1..=1000).contains(&gap) {
                return Err("gap limit must be between 1 and 1000".to_owned());
            }
            if self.names_mode() {
                return self.names_recover(account.trim(), gap);
            }
            util::lez_account(&acct)?;
            let existing = self.store().load()?["deposits"].as_array().cloned().unwrap_or_default();
            for mut rec in existing {
                if rec["account"] == acct.as_str() {
                    if let Ok(rec_dep) = self.deposit_deployment(&rec) {
                        if self.recheck_claimed_nullifier(&mut rec, &rec_dep) {
                            self.store().put_deposit(rec)?;
                        }
                    }
                }
            }
            let deposits = self.deposits_now()?;
            if let Some(reading) = deposits.get("reading").filter(|r| !r.is_null()) {
                return Ok(json!({
                    "account": acct,
                    "gap_limit": gap,
                    "reading": reading,
                    "message": reading["message"],
                    "found_on_this_computer": [],
                }));
            }
            let found: Vec<Value> = deposits["deposits"].as_array().cloned().unwrap_or_default().into_iter().filter(|d| d["account"] == acct.as_str()).collect();
            Ok(json!({
                "account": acct,
                "seed_recovery": { "available": false, "reason": "Recovering from the wallet's seed needs the CLI to derive deposit and exit secrets from it (CLI-CONTRACT.md §2.5, §5). Until then, only positions whose secrets are on this computer can be found." },
                "gap_limit": gap,
                "found_on_this_computer": found,
                "scanned": "the vault's Deposit events, matched against the secrets stored on this computer",
            }))
        })())
    }

    fn recover_exits(&mut self, account: String, eth_dests: String, gap_limit: String) -> String {
        if let Some(f) = self.fixture("recover_exits") {
            return f;
        }
        reply((|| {
            let gap: u64 = gap_limit.trim().parse().map_err(|_| "gap limit must be a number, e.g. 20")?;
            if !(1..=1000).contains(&gap) {
                return Err("gap limit must be between 1 and 1000".to_owned());
            }
            if !self.names_mode() {
                return Err("Recovering unredeemed burns from your recovery phrase needs the Names Wallet (Settings → Wallet). In developer CLI mode, run `lez-bridge recover --eth-dest 0x…` or restore a backup of positions.json.".to_owned());
            }
            let vault = self.deployment().vault;
            let dests = names_mode::parse_recover_eth_dests(&eth_dests, &vault)?;
            self.names_recover_exits(account.trim(), &dests, gap)
        })())
    }

    fn privacy_report(&mut self, choices_json: String) -> String {
        reply(options(&choices_json).and_then(|c| privacy::report(&c)))
    }

    fn admin_status(&mut self) -> String {
        if let Some(f) = self.fixture("admin_status") {
            return f;
        }
        reply(self.admin_status_now())
    }

    fn admin_action(&mut self, action_json: String) -> String {
        if let Some(f) = self.fixture("admin_action") {
            return f;
        }
        reply(options(&action_json).and_then(|a| self.admin_action_now(&a)))
    }

    fn admin_eth_plan(&mut self, action_json: String) -> String {
        if let Some(f) = self.fixture("admin_eth_plan") {
            return f;
        }
        reply(options(&action_json).and_then(|a| self.admin_eth_plan_now(&a)))
    }

    fn admin_eth_pending(&mut self) -> String {
        if let Some(f) = self.fixture("admin_eth_pending") {
            return f;
        }
        reply(self.admin_eth_pending_now())
    }

    fn wallet_status(&mut self) -> String {
        if let Some(f) = self.fixture("wallet_status") {
            return f;
        }
        if !self.names_mode() {
            return reply(Ok(json!({ "mode": "cli", "wallet_dir": self.cfg.wallet_dir, "needs": null })));
        }
        reply(self.names_status())
    }

    fn wallet_connect(&mut self) -> String {
        if let Some(f) = self.fixture("wallet_connect") {
            return f;
        }
        wallet::clear_unreachable();
        reply(wallet::names("request_access", json!([wallet::ACCESS_REASON])))
    }

    fn wallet_request(&mut self, request_id: String) -> String {
        if let Some(f) = self.fixture("wallet_request") {
            return f;
        }
        reply(wallet_request_inner(&request_id))
    }

    fn wallet_request_now(&mut self, request_id: String) -> String {
        if let Some(f) = self.fixture("wallet_request_now").or_else(|| self.fixture("wallet_request")) {
            return f;
        }
        wallet::clear_unreachable();
        reply(wallet_request_inner(&request_id))
    }

    fn relayed_claim_check(&mut self, claim: String) -> String {
        if let Some(f) = self.fixture("relayed_claim_check") {
            return f;
        }
        reply(Ok(self.relayed_check_now(&claim)))
    }

    fn relayed_claim_check_with(&mut self, claim: String, options_json: String) -> String {
        if let Some(f) = self.fixture("relayed_claim_check") {
            return f;
        }
        reply(options(&options_json).map(|o| self.relayed_check_opts(&claim, &o)))
    }

    fn relayed_claim(&mut self, check_id: String, options_json: String) -> String {
        if let Some(f) = self.fixture("relayed_claim") {
            return f;
        }
        reply(options(&options_json).and_then(|o| self.relayed_claim_now(check_id.trim(), &o)))
    }

    fn receive_status(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("receive_status") {
            return f;
        }
        reply(self.receive_status_now(id.trim()))
    }

    fn receives(&mut self) -> String {
        if let Some(f) = self.fixture("receives") {
            return f;
        }
        reply(self.receives_now())
    }

    fn receive_request(&mut self, id: String) -> String {
        if let Some(f) = self.fixture("receive_request") {
            return f;
        }
        reply(self.receive_request_now(id.trim()))
    }

    fn relayed_claim_check_deposit(&mut self, id: String, options_json: String) -> String {
        if let Some(f) = self.fixture("relayed_claim_check") {
            return f;
        }
        reply(options(&options_json).map(|o| self.relayed_check_deposit_now(id.trim(), &o)))
    }

    fn relayed_claim_build(&mut self, check_id: String) -> String {
        if let Some(f) = self.fixture("relayed_claim_build") {
            return f;
        }
        reply(self.relayed_build_now(check_id.trim()))
    }

    fn relayed_claim_submit(&mut self, check_id: String, transaction: String) -> String {
        if let Some(f) = self.fixture("relayed_claim_submit") {
            return f;
        }
        reply(self.relayed_submit_now(check_id.trim(), &transaction))
    }

    fn relayed_claim_status(&mut self, job_id: String) -> String {
        if let Some(f) = self.fixture("relayed_claim_status") {
            return f;
        }
        reply(self.relayed_status_now(job_id.trim()))
    }

    fn relayed_claims(&mut self) -> String {
        if let Some(f) = self.fixture("relayed_claims") {
            return f;
        }
        reply(self.relayed_jobs().map(Value::from))
    }

    fn relayed_claim_cancel(&mut self, job_id: String) -> String {
        reply(self.relayed_cancel_now(job_id.trim()))
    }

    fn relayed_claim_forget(&mut self, check_id: String) -> String {
        reply(Ok(self.relayed_forget(check_id.trim())))
    }

    fn send_back_link(&mut self) -> String {
        reply(Ok(self.send_back_link_now()))
    }

    fn send_back_check(&mut self, code: String) -> String {
        reply(Ok(self.send_back_check_now(&code)))
    }

    fn send_back_plan(&mut self, token: String, denom_index: String, account: String, code: String) -> String {
        reply(self.send_back_plan_now(&token, &denom_index, &account, &code))
    }

    fn send_back_build(&mut self, id: String) -> String {
        reply(self.send_back_build_now(id.trim()))
    }

    fn send_back_burn(&mut self, id: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.send_back_burn_now(id.trim(), &o)))
    }

    fn send_back_submit(&mut self, id: String, transaction: String) -> String {
        reply(self.send_back_submit_now(id.trim(), &transaction))
    }

    fn send_backs(&mut self) -> String {
        reply(self.send_backs_now())
    }

    fn send_back_status(&mut self, id: String) -> String {
        reply(self.send_back_status_now(id.trim()))
    }

    fn send_back_prove(&mut self, id: String) -> String {
        reply(self.send_back_prove_now(id.trim()))
    }

    fn send_back_seal(&mut self, id: String, seal: String) -> String {
        reply(self.send_back_seal_now(id.trim(), &seal))
    }

    fn send_back_settle(&mut self, id: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.send_back_settle_now(id.trim(), &o)))
    }

    fn send_back_release_code(&mut self, id: String) -> String {
        reply(self.send_back_release_code_now(id.trim()))
    }

    fn take_back_check(&mut self, file: String) -> String {
        reply(self.take_back_check_now(&file))
    }

    fn take_back_prove(&mut self, file: String, options_json: String) -> String {
        reply(options(&options_json).and_then(|o| self.take_back_prove_now(&file, &o)))
    }

    fn take_backs(&mut self) -> String {
        reply(self.take_backs_now())
    }

    fn take_back_seal(&mut self, id: String, seal: String) -> String {
        reply(self.take_back_seal_now(id.trim(), &seal))
    }

    fn set_release_prover(&mut self, argv_json: String) -> String {
        reply((|| {
            let v: Value = serde_json::from_str(argv_json.trim()).map_err(|_| "give the prover as a JSON array of strings")?;
            let argv: Vec<String> = v.as_array().ok_or("give the prover as a JSON array of strings")?.iter().map(|x| x.as_str().map(str::to_owned).ok_or("every entry is a string")).collect::<Result<_, _>>()?;
            if let Some(p) = argv.first() {
                let p = PathBuf::from(p);
                if !p.is_absolute() || !cli::is_executable(&p) {
                    return Err(format!("there is no program at {}", p.display()));
                }
            }
            self.cfg.release_prover = argv.clone();
            self.save()?;
            Ok(json!({ "release_prover": argv }))
        })())
    }

    fn set_payout_service(&mut self, url: String) -> String {
        reply((|| {
            let u = url.trim().to_owned();
            if !u.is_empty() {
                config::check_url(&u, "payout service")?;
            }
            self.cfg.settle_rpc = u.clone();
            self.save()?;
            Ok(json!({ "settle_rpc": u, "in_use": self.payout_url(self.deployment()) }))
        })())
    }

    fn set_wallet_mode(&mut self, mode: String) -> String {
        reply((|| {
            let m = mode.trim();
            if !config::WALLET_MODES.contains(&m) {
                return Err("the wallet is \"names\" (the Names Wallet) or \"cli\" (the lez-bridge CLI's own wallet folder)".to_owned());
            }
            self.cfg.wallet = m.to_owned();
            self.registry_cache = None;
            self.save()?;
            Ok(json!({ "wallet": m }))
        })())
    }
}

#[cfg(not(test))]
#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<Bridge>();
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_names;
#[cfg(test)]
mod tests_sendback;
#[cfg(test)]
mod tests_takeback;
#[cfg(test)]
mod tests_relayed;
#[cfg(test)]
mod tests_relay_private;
#[cfg(test)]
mod tests_scaffold;
#[cfg(test)]
mod tests_bridges;
#[cfg(test)]
mod tests_v8;
#[cfg(test)]
mod tests_r6;
#[cfg(test)]
mod tests_r7;
#[cfg(test)]
mod tests_r9;
#[cfg(test)]
mod tests_u5;
#[cfg(test)]
mod tests_devdoc;
#[cfg(test)]
mod tests_kept_calls;
