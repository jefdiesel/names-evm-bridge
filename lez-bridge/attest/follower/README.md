# lc-follower: the RFP-021 update-submitting component

<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

One long-running process that keeps one light-client instance of the RFP-021 attestation program
(`lez-bridge/attest/program`) following Ethereum's finality and sync-committee handoffs, in public
LEZ transactions. It does what the operator loop `public-demo/prove/lc-handoff.sh` does in public
(its rules of 2026-12-21, commit 9b5496a, are the spec: below), as one process with a deferral, a
status server and a clean shutdown; the loop's private path (proofs) is not in it, so it is the
loop with `PRIVATE=never`. Anyone can run one, for any instance, without permission: it needs a
beacon endpoint, LEZ gas in a public account, and nothing on Ethereum (RFP-021 Sup7).

State: ported to LEZ v0.4.1 (this branch's `lez-bridge` CLI and its `--network` profiles) on
2026-12-23. Tested in unit tests, against a stand-in chain, and as the real binary against loopback
stand-ins (`cargo test --locked`: 29 unit tests, 22 engine tests, 13 binary tests). Run before, on
LEZ v0.4.0-rc, on a throwaway local chain with real Sepolia data
(`public-demo/prove/lc-daemon-20261119/README.md` on branch lc-daemon, not on this branch); not yet run against a LEZ
v0.4.1 chain or the public Logos testnet.

## What it does each cycle

1. Reads the instance's config and store from the chain (`getAccount` of their PDAs), Ethereum's
   newest finality update (signature slot, finalized slot) and the payer's balance.
2. Decides (`src/plan.rs`), from those reads alone:
   - the store does not know its next committee → the store's own **period update** (two
     transactions: `PeriodBegin`, `PeriodFinish`);
   - Ethereum is two or more periods ahead → the **next period's update** (catch-up, RFP-021 R7:
     one verified handoff at a time, then a finality update);
   - Ethereum's finality is at least `finality_interval_s` past the store, or in a later period →
     a **finality update**;
   - otherwise nothing, and it says until when.
3. Closes the period jobs it is done with (`attest close-job`, below).
4. A period update goes through the **period gate** (below), unless its Begin is already in on
   chain from this state folder (then its Finish is next, as lc-handoff.sh finishes a pending
   period before its gate): when the gate says wait, a finality
   update signed in the store's own period may still go (the program accepts one while the next
   committee is unknown), else nothing.
5. Waits out a **deferral** drawn for that update (below).
6. Reads the store again; if another operator has moved it, sends nothing (R9).
7. Sends one step through `lez-bridge [--network F] attest update-public` (the CLI fetches the
   update SSZ from `--beacon`, verifies it natively with the program's own code, simulates, then
   sends; a refusal carries its `RFP021-Enn` code, `docs/ERROR-CODES.md`; a transaction over LEZ's
   cycle cap is refused by the simulation and not sent).
8. After an applied send it looks again at once (catch-up, Begin then Finish); after a skip or a
   stale refusal, 30 s later; otherwise at the next poll (`poll_s`, at least 30 s, default 60 s).

It stops by itself, with the reason in the log and the status (exit code 3), when: the payer is
under `balance_floor`; the store is within `ws_margin_s` of its weak-subjectivity deadline
(`RFP021-E04`: the instance must be replaced from a fresh checkpoint, `DESIGN.md` §9.6); or a send
was applied or reverted and the store did not move.

## The rules of lc-handoff.sh, and where each lives here

The gas cap: LEZ v0.4.1 runs at most 10,000,000 cycles per transaction (the CLI's `--gas-limit`
default and cap). A public period Finish or finality update costs about 11k cycles per missing
signer and needs about 443 to 461 of 512 signers (lc-handoff.sh: "a public Finish fits from about
462"; 458 did not fit on 2026-12-03, 474 did). A
transaction over the cap fails its simulation and is not sent: nothing is spent, and a later
update (more signers) is tried.

| lc-handoff.sh | here |
|---|---|
| `FLOOR` 400000000: STOP (exit 3) under it | `balance_floor` (same default), `plan::decide` → `Decision::Stop`, exit 3 |
| `MIN_SIGNERS` 470: public only, no Begin below it while the period ends in more than `PERIOD_MARGIN_HOURS` (6); sent anyway in the last 6 h; an unknown count does not wait | `min_signers`, `period_margin_s` (21600); `plan::period_gate` rule 2; the count from `Beacon::best_update_signers` (`/eth/v1/beacon/light_client/updates?start_period=P&count=1`, popcount of `sync_committee_bits`), cached 10 min (`engine::SIGNERS_TTL_MS`); a failed read keeps the last count read for that period (asked again next cycle), unknown only when none was ever read |
| `public_capped`: a Finish over the cycle cap and no private path → run `capped-pP` = its signers, the job closed, no new Begin until the best update has more signers; "NEEDS A LOOK" once the period is over | `Sent::OverCap` (the CLI's "exceeded its cycle budget", signers from its "N/512 signers" line), `Follower::public_capped`, `<state>/jobs/capped-p<P>`, `plan::period_gate` rule 1 (status `needs_look: true`, log level error) |
| `close_jobs` / `job_done`: each period job closed once its Finish is in (`attest close-job`), failures kept in run `open-jobs` and retried, a job the chain no longer holds dropped | `Follower::close_jobs`, `<state>/jobs/open-jobs`; the job PDA is read first, so the CLI runs only for a Done job or an open one whose store has moved (the program refuses any other); a failed close is tried again 5 min later (`engine::CLOSE_RETRY_MS`) and never stops the follower |
| a pending period (a Begin already in) is finished before the gate is asked | `Follower::pending_job` in `cycle_inner`: a job open on the current store, from this state folder, not in `open-jobs` |
| a Finish refused for another reason: retried next time; a pending Finish refused again: dropped (its job closed) | `Follower::period` (`finish-refused` in the job folder); the dropped update's job id stays in `open-jobs`, and a Begin the CLI refuses because that job exists is not finished again |
| a finality update every attempt; over the cap or refused: "no finality update", tried next time | `plan::finality_step`; over the cap: tried again one epoch later (`engine::EPOCH_MS`), no backoff |
| after an applied update: STOP if the store did not move | `after_send` (unchanged) |
| `check_start_guards`: refuse a `NETWORK_PROFILE` that does not exist, and the public Logos testnet without one (`OFFICIAL_CHAIN=1`, a sequencer that is not loopback or lez.nameswallet.app, or zone 52a0e231…1bcb) | `Config::check_start_guards` and `Config::is_official_chain` at `run`/`once` (exit 2); also a profile whose `lez_zone_id` is not the chain's (`getZoneId`); the PRIVATE/PRIV guards do not apply (public only) |
| `--network $NETWORK_PROFILE` on every CLI call | `network_profile`, passed as `--network F` before `attest` (the CLI's flag is not global); without one an inherited `LEZ_BRIDGE_NETWORK` is cleared |
| the tiered alarm: `ALARM_WARN_HOURS` 96, `ALARM_PAGE_HOURS` 48, `ALARM_EMERGENCY_HOURS` 18, `PROOF_HOURS` 6 | `alarm_warn_h`, `alarm_page_h`, `alarm_emergency_h`, `alarm_stop_h`; `plan::alarm_level`; status `alarm`, an `alarm` log line when the level changes |
| the PRIVATE path (proofs under guard.sh) | not here: a period that cannot go public waits at the gate and says NEEDS A LOOK |

Tests: `tests/engine.rs` mirrors lc-handoff's four tests of 2026-12-21 (`test_lc_handoff.py`) one for
one (`public_only_waits_for_more_signers_inside_the_period`,
`public_only_sends_once_the_period_is_almost_over`,
`public_only_finish_over_the_cap_closes_the_job_and_sends_no_new_begin`,
`finish_applied_closes_its_job_and_a_failed_close_is_retried`), plus
`a_capped_period_that_ends_without_a_better_update_needs_a_look`,
`with_the_period_gated_a_finality_update_in_the_store_s_own_period_still_goes`,
`a_finality_update_over_the_cap_waits_an_epoch_and_is_no_failure` and
`a_pending_finish_refused_twice_is_dropped_and_not_finished_again`,
`a_begin_already_in_is_finished_whatever_the_gate_says` and
`a_failed_signer_read_keeps_the_last_count_and_the_gate_shut`; `plan.rs` tests the gate and
the alarm tiers, `config.rs` the start guards, `tests/binary.rs` the guards and the argument order
with the real binary.

## The requirements

| RFP-021 | How |
|---|---|
| R4 "a component restarted after an outage resumes from its last verified state without re-verifying from the original checkpoint, and without accepting a handoff it has not verified" | Every cycle starts from the store on chain: nothing about the light client is kept locally. Every update, handoffs included, is verified natively by the CLI and again by the program before it applies. Test: `catches_up_over_three_periods_from_the_chain_alone`, `a_restart_finishes_the_open_job_instead_of_beginning_another`. |
| R5 "able to resume without duplicating work already done" | Read failures back off 30 s, 60 s, … 15 min, and honour `Retry-After` (`backs_off_on_read_failures_and_honours_retry_after`). A period job is found **on chain**: the update a Begin used is kept under `<state>/jobs/p<period>-<store hash>/update.ssz`, and the job PDA of (store, update digest) is read before any Begin; an open job is finished, never begun again. |
| R9 "checks whether an update is still needed immediately before submitting, and does not submit one another party has already applied" | The store is read again right before each send (Begin, Finish, finality): a changed store means skip (`the_re_read_right_before_sending_catches_a_race`). A Begin whose job another operator opened is refused before sending (simulation; no gas) and the follower finishes that job (`a_job_another_operator_opened_is_finished_not_begun_again`). What remains is the CLI's own run (fetch + native check, seconds): a race inside it ends in a refusal or a revert, which is "what contention makes unavoidable". |
| R10 deferral | below |
| U3 "Logos Ethereum core module … consensus and execution RPC endpoints, structured logging, and a clean shutdown path" | `ethereum_source`: `auto` (default) uses the Logos `beacon_api_module` when it answers through Logos Core, else the configured beacon APIs; `logos_module` requires it; `rpc` never uses it. Only the decision's two slots and the chain-id check come through the module; the update bytes do not (below, [ext]). The execution endpoint (`eth_rpc_module.raw_rpc`, or `execution_rpc`) must report the instance's chain id at start. JSON log lines on stderr. SIGTERM/SIGINT: a running send finishes, the status says "stopped", exit 0; a second signal stops the send. |

### The Logos Ethereum core modules

`logos-co/logos-evm-beacon-api-module` (`beacon_api_module` 0.2.0, `aca138e`, 2026-11-05) and
`logos-co/logos-evm-eth-rpc-module` (`eth_rpc_module` 0.2.0, `6965f32`), read 2026-11-19. The
follower calls `beacon_api_module.lc_request(<chain>, "getLightClientFinalityUpdate", "{}", "", 0)`
and `config_status()`, and `eth_rpc_module.raw_rpc(<chain>, "eth_chainId", "[]")`, through
`logos_call` (default `logosctl --json call`). Tested against a stand-in `logosctl` only (unit
test and `ethereum_through_the_logos_modules_and_a_wrong_chain_refused`); never run against the
real modules.

**Exactly what comes through the Logos Ethereum module, and what does not:**
- through `beacon_api_module`: the decision inputs only, Ethereum's newest finality update's
  signature slot and finalized slot (from its JSON);
- through `eth_rpc_module`: the start-up check that the execution chain is the instance's;
- **not** through either: the update itself. The program takes the update's SSZ, the beacon module
  answers JSON only (it asks providers with `Accept: application/json`), so every update that is
  verified and sent is fetched by the CLI from a beacon API in `beacon_rpc`. `beacon_rpc` is
  therefore required in every mode. **[ext]** An SSZ option on `lc_request` would close that.
- When the CLI's beacon API is behind the source that decided (the store did not move, the CLI
  finds nothing newer), the follower backs off and says so (`source_behind` in the log); it does not
  count it as another operator's send (`a_cli_beacon_behind_the_deciding_source_backs_off_not_skipped_other`).

**Beacon APIs for sends** (review finding 5). Each send tries the `beacon_rpc` entries in turn while
a run fails before submitting anything (an endpoint down or refusing); the one that worked goes first
next time; an answer about the update itself (applied, refused, reverted) is final
(`a_dead_first_beacon_api_does_not_stop_sends`).

**URLs with keys** (review finding 6). This branch's CLI takes the beacon API only as `--beacon`
(lc-daemon's CLI also read `LEZ_BRIDGE_BEACON`), and a command line is visible to every user in
`ps`. So a `beacon_rpc` URL with anything that could be a key (user info, a path, a query) is
refused at start (exit 2); use a keyless URL or a loopback proxy. The sequencer still goes through
`LEZ_BRIDGE_SEQUENCER` only. The status file (mode 600, in a mode-700 state folder), `GET /status`,
the log, run logs (mode 600) and every error show URLs as `scheme://host[:port]` only
(`keyed_urls_stay_out_of_argv_status_and_log`).

## Deferral (R10) and what it does to latency

**Strategy.** When a cycle decides an update is due, the follower waits
`d = SHA256("lc-follower/defer/v1" ‖ operator ‖ instance ‖ target) mod (max_defer_s + 1)` seconds,
where `target` names the update (`finality-after:<store slot>`, the store slot it moves on from, so a new Ethereum epoch during the wait does not restart it; or `period:<n>`). Then it reads the
store again and sends only if no one else has. Because `target` changes with every update, and
`operator` differs per operator, which operator's deferral is shortest changes from update to
update: over many updates each operator sends a share and pays for it, instead of the fastest one
always sending (`deferral_changes_per_update_and_per_operator`: over 200 updates two operators each
go first more than 70 times; `a_new_epoch_during_the_deferral_keeps_the_same_deadline`). Two
operators whose Begins cross (same update, same job id) do not stop: the loser's reverted Begin is
counted and the job is finished once (`two_operators_racing_a_begin_neither_stops_and_the_job_is_finished_once`). The draw is deterministic for (operator, update), so a restart does not
re-roll it. An operator who sets `max_defer_s` to 0 sends first more often and pays for it.

**Effect on latency** (default `max_defer_s` 300):
- one operator: the update waits `d`, on average 150 s, at most 300 s;
- n operators: the first to send waits the smallest of n draws, on average 300/(n+1) s (100 s with
  two, 60 s with four);
- on top of the cadence the operator chooses (`finality_interval_s`, default 1800 s).

**Measured cadence without deferral** (the two shell loops on the public demo chain, every 30
minutes, read-only from their logs on 2026-11-19): the finality-only loop sent 51 updates from
2026-11-17 18:23 to 2026-11-18 19:37 UTC; the handoff-capable loop sent 53 from 2026-11-18 00:45 to
2026-11-19 00:49 UTC, plus one period update (Begin and Finish 12 s apart). At each send the new
head was 13.4 to 19.5 minutes old (median 16.5; 13.5 to 24.2, median 16.6, for the other loop):
Ethereum's own finality delay (two epochs, 12.8 minutes) plus up to one epoch. Just before each
send the store's head was a median 46 minutes old (at most 50). With the follower's defaults the
store's head is at most about 30 min (interval) + 12.8 min (finality) + 6.4 min (epoch) + 5 min
(deferral), about 54 minutes old, and on average about 2.5 minutes older than with the loops when
one operator runs. Measured with the follower itself on a throwaway local chain (2026-11-19, two followers, `max_defer_s`
120, `finality_interval_s` 600; `public-demo/prove/lc-daemon-20261119/README.md` on branch lc-daemon): the new head was
14.0–18.7 minutes old when its update landed, about the same as the loops, since the interval and
the deferral were shorter; the two operators split the sends 7 : 2 and 4 : 2. `tools/latency.py <log>…`
prints these figures from either kind of log (the follower's `applied` lines carry `store_slot_before`
and `store_slot` for it).

## Operator journey

1. **Install.** Build: `cd lez-bridge/attest/follower && cargo build --release` (no LEZ, risc0 or
   BLS dependency: it builds anywhere). You also need this branch's `lez-bridge` CLI (`lez-bridge/cli`,
   LEZ v0.4.1, with the public-update commands `attest update-public` and `attest close-job`).
2. **Configure.** Make a public account in a wallet folder (`lez-bridge wallet account new public`
   with `LEE_WALLET_HOME_DIR` set), fund it with LEZ gas, and write a config (JSON):

   ```json
   {
     "program": "<attestation program id>",
     "instance": "0x<instance id>",
     "operator": "Public/<your account id>",
     "lez_rpc": "http://127.0.0.1:<port>",
     "ethereum_source": "auto",
     "beacon_rpc": ["https://lodestar-sepolia.chainsafe.io"],
     "execution_rpc": ["https://ethereum-sepolia-rpc.publicnode.com"],
     "cli": "/path/to/lez-bridge",
     "wallet_dir": "/path/to/wallet",
     "password_file": "/path/to/password (mode 600; omit for an empty password)",
     "state_dir": "/path/to/state",
     "status_listen": "127.0.0.1:<port>"
   }
   ```

   Optional: `poll_s` (≥ 30, default 60), `finality_interval_s` (1800), `max_defer_s` (300),
   `balance_floor` (decimal text, default 400000000: four full-limit updates), `ws_margin_s` (3600),
   `child_timeout_s` (900), `logos_call` (`["logosctl","--json","call"]`), `network_profile`,
   `official_chain` (false), `min_signers` (470), `period_margin_s` (21600), `alarm_warn_h` (96),
   `alarm_page_h` (48), `alarm_emergency_h` (18), `alarm_stop_h` (6). Any key can be overridden with
   `LCF_<KEY>` (lists comma-separated). A password is never a setting.

   **On the public Logos testnet** (`networks/logos-testnet.json`): set `network_profile` to that
   file, run `deploy/lez-loopback-forward.py` and set `lez_rpc` to its loopback address (the
   profile's `lez_rpc_forward`, `http://127.0.0.1:3601`): the CLI talks only to loopback or the
   bridge's demo chain, and the follower reads the chain through the same address. Without
   `network_profile` the follower refuses to start on the public Logos testnet.
3. **Check.** `lc-follower check --config <file>` reads everything and prints the decision; it sends
   nothing.
4. **Run.** `lc-follower run --config <file>` (under launchd/systemd, or `nohup`). Stop with SIGTERM.
   - One follower per state folder: it holds `<state>/lock` (flock) for its life and hands it to
     every CLI it starts, so a second follower exits 2, also while a CLI left by a follower that was
     killed outright still runs (`a_second_follower_on_the_same_state_folder_exits_2`,
     `a_cli_left_by_a_killed_follower_keeps_a_new_follower_out_until_it_ends`).
   - The CLI runs in its own process group: a Ctrl-C or a SIGTERM to the follower's group reaches the
     follower only, which lets the running send finish
     (`a_group_wide_sigterm_still_lets_the_running_send_finish`). A second signal, or
     `child_timeout_s`, kills the CLI's group.
   - **systemd:** `KillMode=mixed` (SIGTERM to the follower only, the final SIGKILL to the whole
     cgroup) and `TimeoutStopSec` above `child_timeout_s` (default 900 s) plus a margin; with the
     default `KillMode=control-group` the CLI is signalled too and a send can be cut.
     **launchd:** `ExitTimeOut` above `child_timeout_s` plus a margin (its default is 20 s).
5. **Monitor.**
   - `GET http://127.0.0.1:<port>/status`, or `lc-follower status --config <file>` (the file
     `<state>/status.json`, rewritten only when it changes): state (`following`, `deferring`,
     `submitting`, `backoff`, `stopped`), the store's slot/period/committees, Ethereum's finalized
     slot, the lag in slots, balance, the pending update and its deferral, the last transaction,
     `period_wait` (the gate's message while a period update waits) and `needs_look`, `alarm`
     (`level`, `hours_left`), `open_jobs`, and counts (`submitted`, `skipped_other`, `refused`,
     `reverted`, `over_cap`, `closed`).
   - **A stalled instance:** `lag_slots` keeps growing (more than about 300 slots, an hour, with the
     defaults) or the state stays `backoff`/`stopped`. Anyone may then start a follower for it.
   - **Needs a look:** `needs_look` true (a period over whose best update does not fit a public
     Finish: a private update, `attest update --kind period`), or `alarm.level` `page` or worse.
   - Log lines: `defer`, `skip`, `applied`, `refused`, `reverted`, `over_cap`, `period_wait`,
     `closed`, `close`, `dropped`, `alarm`, `signers`, `backoff`, `stop`, `exit`.
   - Each CLI run's output: `<state>/runs/` (the newest 400 kept).

**Running beside others.** Expect some updates to be sent by others (`skipped_other` grows): that
is the deferral working. A lost race costs nothing when it is caught before sending (R9); a race
inside the CLI's own few seconds can end in a revert, which costs that transaction's fee. No party is
obliged to operate; liveness rests on someone choosing to spend the gas.

## Files

`src/plan.rs` decisions, deferral, backoff · `src/engine.rs` one cycle (traits `Chain`, `Beacon`,
`Submitter`, `Clock`) · `src/sources.rs` Logos module and RPC readers · `src/submit.rs` the CLI ·
`src/codec.rs` PDAs and account layouts (golden vectors from the public demo chain in
`tests/data/stores.json` and `tests/data/instance.json`: real store, config and anchor accounts) · `src/status.rs` status file, loopback server, log lines ·
`src/config.rs` (also the start guards) · `src/main.rs` · `tests/engine.rs` the stand-in chain ·
`tests/binary.rs` the binary against loopback stand-ins. In the state folder: `jobs/p<period>-<store
hash>/` (a period job's `update.ssz`, `prev.bin`, `begun`), `jobs/open-jobs` (jobs to close, as
lc-handoff's run `open-jobs`), `jobs/capped-p<P>` (as run `capped-pP`), `runs/`, `committees/`,
`status.json`, `lock`.
