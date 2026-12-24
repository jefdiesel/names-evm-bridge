# Running the bridge operator headless (RFP-022 and RFP-021, Usability #3)

The bridge's long-running parts run as one Logos core module, **`lez_bridge_operator`**, inside the headless Logos
Core daemon (`logosctl`). The RFP-021 light-client update submitter runs the same way in its own module,
**`lez_light_client`** (the bridge only reads the light-client instance it keeps current).

This page is the operator journey: install, configure, run, monitor, stop and upgrade. The commands below were run
on a the test machine (Apple Silicon) on 2026-12-23 against Sepolia and the LEZ testnet (the operator package was built with
`nix build .#lgx` inside `modules/lez_bridge_operator`); the outputs shown are from that run.

**Status (2026-12-24):** the module and its runner are built and tested headless on the test machine with Sepolia and a
soak LEZ chain. `outbound_watch` and `outbound_prep` paged on the v5 gate's revert and came back by `autostart` after
a restart. `claim_relay` bound a fresh payer, served and refused requests in a dry run and posted nothing. The light
client job (`modules/lez_light_client`) made a real finality send. The watch role ran as a LaunchAgent: launchd
restarted it after `kill -9` and the uninstall left nothing behind (see "As a service"). Real sends on the official
chain wait for the v8 deploy.

## What it needs

| Module | Version | What for |
|---|---|---|
| `lez_bridge_operator` | 0.1.0 | the jobs, their config, status, events and log |
| `eth_rpc_module` | 0.2.1 (logos-co/logos-evm-eth-rpc-module 46ff432d) | Ethereum reads (loaded with the operator module, as its dependency) |
| `lez_core` | 0.8.1 **with PR #90**: logos-execution-zone-module d3f1f6d9 or later (still labelled 0.8.1, still on LEZ v0.4.1). 55c5bda9 reads but cannot send: its sends fail with "Public transaction has no signing account to pay its fees" or the program's E12 "must sign" | LEZ reads and sends, with the operator's wallet (`claim_relay`: the payer's wallet, reads only) |
| `beacon_api_module` | 0.2.x (logos-co/logos-evm-beacon-api-module 5914fdbb) | Ethereum light-client data (the light-client job only) |
| `logosctl` | 0.4.0 (logos-co/logos-logoscore-cli, `#ctl`) | the headless daemon and its CLI |

`eth_rpc_module` and `beacon_api_module` are not in the public Logos catalog yet: build them from source (below) or
take them from our catalog.

## Install

Build each package with nix (Linux x86_64 or aarch64, macOS Apple Silicon); every build pulls from the Logos binary
cache. The operator's flake gives its packages for `aarch64-darwin`, `x86_64-linux` and `aarch64-linux` (all three
evaluate; the Mac package is built and run, the Linux ones are not built yet):

```sh
nix build 'github:logos-co/logos-logoscore-cli?ref=0.4.0#ctl' -o logos
nix build 'github:logos-co/logos-evm-eth-rpc-module?rev=46ff432dbd639350a9b5354f9aa88f133f113a66#lgx' -o ethrpc-lgx
nix build 'github:logos-blockchain/logos-execution-zone-module?rev=55c5bda9da9cf34f893b7d069fe6e7907788b96b#lgx' -o lez-lgx
nix build '<this repository>?dir=modules/lez_bridge_operator#lgx' -o operator-lgx
```

Then start a daemon with its own folder and install the packages into it:

```sh
C="./logos/bin/logosctl --config-dir $HOME/bridge-operator"
$C daemon start --detach
$C install ethrpc-lgx/logos-eth_rpc_module-module-lib.lgx -y
$C install lez-lgx/logos-lez_core-module-lib.lgx -y
$C install operator-lgx/logos-lez_bridge_operator-module-lib.lgx -y
```

The packages are unsigned test builds today; `install` says so and goes on.

## Configure

Load the modules (the operator module loads `eth_rpc_module` with it):

```sh
$C module load lez_bridge_operator
$C module load lez_core
$C call eth_rpc_module init_defaults
$C call eth_rpc_module set_network_scope both
```

`eth_rpc_module` comes with public endpoints for Ethereum mainnet, Sepolia and Hoodi (`config_status` lists them).
Use your own node for anything real: `$C call eth_rpc_module patch_chain_endpoint 11155111 https://your-node`.

The operator module takes one JSON document. It refuses an unknown key, an interval outside 1 s to 24 h, a job it
does not know, a relative password-file path and a password file others could read (below), and keeps the last good
config:

```sh
$C call lez_bridge_operator configure '{"chain_id":11155111,"jobs":{"noop":{"interval_s":2},"probe":{"interval_s":30}}}'
```

| Field | Meaning |
|---|---|
| `chain_id` | the Ethereum chain the jobs read (11155111 = Sepolia) |
| `jobs.<name>.interval_s` | seconds between a job's steps |
| `jobs.<name>.autostart` | `true`: start the job when the module loads and finds this config stored (default `false`); an outbound job must be configured to take it |
| `password_file` | absolute path of a mode-600 file holding the LEZ wallet password (jobs that send only); the module never logs, returns or stores its content, and `status` shows only whether one is set |

**The password file is checked** wherever a config names it (`configure`, and the stored config each time the module
loads) and again before a job opens it: it must be a regular file (not a symbolic link) owned by the user the daemon
runs as, and neither its group nor others may read or write it. Otherwise `configure` answers `invalid_config` with
the reason and the fix, e.g. `password_file /srv/op/lez.pw has mode 0644: its group or others can read or write it;
chmod 600 /srv/op/lez.pw`, and a stored config that fails it is not applied at load (an `alarm` from `operator`
and a `config_load_failed` log line say why; no job autostarts). The check reads only the file's metadata, never its
contents.

The config is saved as `config.json` in the module's data folder
(`<config-dir>/data/lez_bridge_operator/<instance>/`) and loaded again whenever the module loads.

## Run

```sh
$C call lez_bridge_operator plan probe       # what the next step would call; calls nothing
$C call lez_bridge_operator run_once probe   # one step now, without starting the loop (for cron and tests)
$C call lez_bridge_operator start probe      # the loop, on its own thread
$C call lez_bridge_operator stop probe       # returns at once ("stopping"); the job ends its step and stops
```

Starting a running job is refused (`already_running`). A job marked `"autostart": true` starts by itself when the
module loads and finds its stored config (after a daemon restart, `module load` is enough): the module logs an
`autostart` line and emits `job_state … running`, as `start` does; a job that cannot start raises an `alarm`
(`autostart: …`). `configure` itself starts nothing. Jobs without `autostart` wait for `start` (a service manager
runs it after `module load`, below). Restarted jobs resume from chain state as before.

## Monitor

- **Status:** `$C call lez_bridge_operator status`: every job's state (`stopped`, `running`, `stopping`, `error`),
  its step count, last step (time and what it did), next run and last error. The same document is kept in
  `status.json` in the data folder.
- **Events:** `$C watch lez_bridge_operator` prints `job_state`, `step_done` and `alarm` events as they happen, one
  JSON object a line, e.g. `{"event":"job_state","data":{"arg0":"probe","arg1":"running"},...}`.
- **Log:** one JSON object a line (`ts`, `job`, `level`, `event`, fields) in `operator.log` in the data folder (a new
  file past 5 MB, one old kept) and in the daemon log, `<config-dir>/logs/daemon.log`.

## outbound_watch: watching the gate's pending update

`outbound_watch` is `deploy/l1sig-watchd.py tick` as a job. Once a tick it reads the L1SigGate's `pending()`,
`CONTEST_WINDOW()`, `checkpointTipId()`, `halted()` and `dispute()` at the finality block. With a pending update it
checks the channel's final posts, from the update's start parent post to the node's last irreversible block, and says
plainly whether the owner must act. **It never calls `contest` or `finalize`, proves nothing and holds no key.**

```sh
$C call lez_bridge_operator configure '{"chain_id":11155111,"jobs":{"outbound_watch":{
  "gate":"0x…","node_url":"http://127.0.0.1:8080","start_msg":{"msg":"0x…","slot":6258563},"autostart":true}}}'
$C call lez_bridge_operator run_once outbound_watch
$C call lez_bridge_operator start outbound_watch
```

| Field | Meaning |
|---|---|
| `gate`, `node_url` | given together; until then the job is unconfigured and `start` / `run_once` refuse it (`not_configured`), and `autostart` is refused |
| `gate` | the L1SigGate (0x + 40 hex), read only, through `eth_rpc_module` |
| `node_url` | a Logos Blockchain node's HTTP API (`http://`, no key in it) |
| `start_msg`, `start_slot` | the first update after a deploy starts from the checkpoint's post: its MsgId and L1 slot (`{"msg": "0x…", "slot": N}`), or only the start parent post's slot; later the job learns the slot from the last OK |
| `page_hours` | page when the check is still incomplete with this much of the contest window left or less (default 6; in (0, 1000]) |
| `stale_hours` | warn when no update was accepted for this long (default 36; in (0, 1000]) |
| `lookback_blocks` | how far back the job searches Ethereum logs for the pending update's `submit` transaction, once per update (default 9,000, about 30 h; 1 to 100,000) |
| `eth_finality` | `"finalized"` (default) or `{"below_latest": N}`, N at most 1,000 |
| `interval_s` | default 10800 (3 h), at least 900 (a tick reads about 1,000 node blocks at one GET a second) |

It takes none of outbound_prep's settings (`lez_rpc`, `outbound_host`, `l1sig`, `elf`, `genesis`, `cover`,
`min_hours`, `step_timeout_s`).

**Levels**, as the Python: `page` (the check found a conflict: prove the evidence and contest while the window is
open; the check could not run, or the start slot is unknown; the check is still incomplete with `page_hours` or less
of the window left; the window closed with no OK; a dispute is open; the gate is halted), `warn` (incomplete with
more time left, normal early in a window; the window closed after an OK, so the owner's `finalize` is open; no update
accepted for `stale_hours`) and `ok` otherwise. Every tick emits `step_done` with the level and the line; a page, and
a change of level, also raise an `alarm`. `status` shows the last tick as `jobs.outbound_watch.watch`.

**Files** (`<data folder>/outbound_watch/`): `state.json` (anchor slots, per-update records, the checkpoint tip, the
level), `status.json`, `alarm` (the level), `last.txt`, `watch.log`, and each check's posts and evidence in
`runs/<journal digest>/<time>/`, the newest 4 kept.

## outbound_prep: preparing the outbound update

`outbound_prep` is `deploy/l1sig-updater.py prep` as a job: once a tick it reads the gate and its vault on
Ethereum, and when no update is pending or ready it picks the next update from the channel's final posts, builds and
checks its witness, reads the LEZ blocks it covers, runs the executor's three steps, checks their journals against the
gate and the vault, and writes `ready/<N>/` with `NEXT.txt`: the owner's proof and submit commands. **It never proves,
signs or sends, and holds no key.** The proof (a GPU) and the `submit` / `finalize` sends stay the owner's steps.

```sh
$C call lez_bridge_operator configure '{"chain_id":11155111,"jobs":{"outbound_prep":{
  "gate":"0x…","node_url":"http://127.0.0.1:8080","lez_rpc":"http://127.0.0.1:3601",
  "outbound_host":"/opt/lez-bridge/bin/outbound_host","l1sig":"/opt/lez-bridge/bin/l1sig",
  "genesis":{"tip":24739,"state":"/opt/lez-bridge/state0.bin"},
  "start_msg":{"msg":"0x…","slot":6258563}}}}'
$C call lez_bridge_operator plan outbound_prep       # every read, GET, POST and step a tick would make; calls nothing
$C call lez_bridge_operator run_once outbound_prep   # returns at once; the result comes as step_done (and alarm)
$C call lez_bridge_operator start outbound_prep
```

| Field | Meaning |
|---|---|
| `gate`, `node_url`, `lez_rpc`, `outbound_host`, `l1sig` | given together; until then the job is unconfigured and `start` / `run_once` refuse it (`not_configured`) |
| `gate` | the L1SigGate (0x + 40 hex); it and its `VAULT()` are read through `eth_rpc_module` at the finality block |
| `node_url` | a Logos Blockchain node's HTTP API (`http://`, no user info, query or fragment), read at one GET a second |
| `lez_rpc` | the LEZ sequencer's JSON-RPC (`http://`; for the public testnet the loopback forwarder `deploy/lez-loopback-forward.py`) |
| `outbound_host`, `l1sig` | absolute paths of the executor's binaries, installed by the operator (below) |
| `elf` | optional: the deploy's guest ELF; the guest step then runs it pinned to the gate's `UPDATE_IMAGE_ID()` |
| `genesis` | the first update's state: `{"tip": <checkpointTipId()>, "state": "/abs/state0.bin", "blocks": "/abs/dir"}` (`blocks` optional), from `l1sig genesis`; copied in once |
| `start_msg`, `start_slot` | the checkpoint post and its L1 slot (`{"msg": "0x…", "slot": N}`), or only the slot; not needed once outbound_watch (same module) or an earlier prep knows it |
| `cover` | the last LEZ block an update must cover (default: as far as final posts allow) |
| `min_hours` | after the first prepared update, prepare the next only when the checkpoint moved at least this long ago (default 0) |
| `step_timeout_s` | a step's timeout (default 14400 = 4 h, 60 to 86400) |
| `eth_finality` | `"finalized"` (default) or `{"below_latest": N}` |
| `interval_s` | default 3600, at least 900 |

**The executor's binaries.** `outbound_host` (`lez-bridge/outbound/host`) and `l1sig` (`lez-bridge/outbound-l1sig/host`)
cannot be linked into the module (they need `lee_core` from git, RISC Zero's prover and its guest toolchain), so the
job runs the copies the operator built and named in the config: fixed argument lists (no shell, never `--prove`),
stdin closed, output into the step's log, the timeout above, and a stop or a timeout kills the step's whole process
group. Each must be a regular executable file its group and others cannot write, or the tick pages before it runs
anything.

**Files** (`<data folder>/outbound_prep/`, the Python's `U/`): `status.json` (what `status` shows as
`jobs.outbound_prep.prep`: `level`, `line`, `checkpoint_tip`, `checkpoint_msg`, `ready`, `anchor`), `alarm` (the
level), `updater.log` (one line a tick), `state.json`, `states/<tip>.bin`, `blocks/block-<id>.bin`, `prep/<time>/`
(the newest 8 ticks' work: posts, witness, step logs) and `ready/<N>/`.

**Levels**, as the Python: `ok` (nothing to do: an update pending, the gate halted or disputed, the posts not final yet, `min_hours` not
passed), `warn` (an
update is ready: the line names its `NEXT.txt`) and `page` (a read failed, a step failed or wrote something the checks
refuse, or the config misses something; the line says which and names the log). Every tick emits `step_done`; a page,
and a change of level, also raise an `alarm`.

**The owner's step.** `ready/<N>/NEXT.txt` lists the proof command (`colab-prove.sh update …`), the `submit` send with
the files in that folder, and the `finalize` send after the contest window. The next update is prepared once that one
is submitted and finalized.

## claim_relay: the fee payer of relayed claims

`claim_relay` is `public-demo/relayer/relayer.py` as a job: a user whose public account holds no LEZ for the fee
signs a claim (or a burn, the send-back) that names the relay's payer as its fee payer, and the relay checks it, adds
the payer's signature and posts it, within caps. Its decisions are the Python's (the agreement test replays every
`test_relayer.py` scenario on both); the co-sign and the post run in the operator's `lez-bridge relay-cosign`
(below). **It relays public claims and burns only**: a private claim needs the user's own secrets and proof.

```sh
$C module load lez_core
$C call lez_bridge_operator configure '{"chain_id":11155111,"password_file":"/srv/op/relay/pw","jobs":{"claim_relay":{
  "relay":{"listen":"127.0.0.1:3297","sequencer":"http://127.0.0.1:3601","cli":"/opt/lez-bridge/bin/lez-bridge",
    "wallet_config":"/srv/op/relay/wallet_config.json","wallet_storage":"/srv/op/relay/storage.json",
    "bridge":"…","token_program":"…","payer":"Public/…","auth_file":"/srv/op/relay/auth","bind_payer":true}}}}'
$C call lez_bridge_operator plan claim_relay       # the settings, the routes and every call a request and a pass make; calls nothing
$C call lez_bridge_operator start claim_relay      # opens the payer's wallet, checks, binds the listener
$C call lez_bridge_operator run_once claim_relay   # one reconcile pass on its own thread
```

The RPC filter (`public-demo/proxy/lez-rpc-proxy.py --relay 127.0.0.1:3297 --relay-bridge <bridge>`) stays the
public edge and forwards `bridge_relayInfo`, `bridge_relayClaim` and `bridge_relayBurn` to the listener's
`GET /relay/info`, `POST /relay` and `POST /relay/burn`, as it does for `relayer.py`; the bridge app and
`lez-bridge claim --relay` are unchanged. `bridge_settle*` stays with `public-demo/settle/settle.py`.

| Field | Meaning |
|---|---|
| `relay.listen` | the listener, loopback only (`127.0.0.1:PORT`, `[::1]:PORT`) |
| `relay.sequencer` | the LEZ sequencer, `http://` on loopback (the forwarder for a remote chain): the CLI's `LEZ_BRIDGE_SEQUENCER` and the relay's JSON-RPC reads; it must be the sequencer of the wallet `lez_core` has open, or the start refuses |
| `relay.cli` | the operator-installed LEZ v0.4.1 `lez-bridge` (absolute path; a regular executable its group and others cannot write) |
| `relay.wallet_config`, `relay.wallet_storage` | the payer's wallet files (absolute, any names): opened in `lez_core` with the `password_file`, and linked for the CLI as `cli-home/wallet_config.json` and `cli-home/storage.json` (links, never copies) |
| `relay.bridge`, `relay.token_program`, `relay.payer` | base58 account ids (`Public/` taken off); the payer is an account of its own |
| `password_file` (top level) | the payer wallet's password: required for this job; it goes to `lez_core.open` and to the CLI as `LEE_WALLET_PASSWORD` in its environment only, read again for each use |
| `relay.max_gas`, `max_fee`, `min_payer_balance` | 250000, 2500000, 10000000: what one relay may cost, and the balance it keeps |
| `relay.daily_max`, `ip_daily_max`, `ip_daily_checks` | 100, 5, 50: relayed claims a rolling 24 h, per client, and checks per client |
| `relay.burns`, `burn_daily_max`, `ip_daily_burns` | true, 50, 5: send-backs relayed too, and their caps |
| `relay.max_relays`, `max_drops`, `retry_after_s` | 1, 3, 90: posts per claim, drops before a claim is refused, a client's wait after a drop |
| `relay.drop_confirm_blocks`, `repost_after_blocks`, `max_reposts` | 1, 12, 2: the posting rule in LEZ blocks (below) |
| `relay.max_tx_bytes` | 8192 (12288 for a light-client bridge's claims) |
| `relay.relay_queue`, `cli_timeout_s`, `busy_retry_s` | 2, 180, 15: requests that may wait while one is decided, the CLI's timeout, the retry hint when busy |
| `relay.auth_file` | optional: the filter's shared secret (a mode-600 file, at least 32 characters); only with it is the filter's `CF-Connecting-IP` believed, else every client is its TCP peer |
| `relay.desk_state` | optional: the fee-grants daemon's `state.json` (read only): only deposits made through the desk are relayed |
| `relay.network` | optional: a `networks/<name>.json` profile for the CLI (`LEZ_BRIDGE_NETWORK`) |
| `relay.dry_run` | check every request, never post (default false) |
| `relay.bind_payer` | write the payer's chain binding at the start when it is missing and the payer has never signed here (default false) |
| `interval_s` | the reconcile pass, default 15, at least 3 |

**The start** (the job's first tick, again on each tick until it succeeds) opens the payer's wallet in `lez_core`
unless one is open, checks that `lez_core` reads from `relay.sequencer`, reads the payer's account and balance, and
checks the **payer binding**: `relay-chain.json` beside the wallet storage names the payer, the chain's channel id and
genesis hash; a payer bound to another chain is refused, and with no binding the start refuses unless `bind_payer`
writes one (only for a payer whose nonce here is 0). `status` shows each call by name with its result
(`jobs.claim_relay.relay.checks`), so a refusal names the step. Then the listener opens.

**One request at a time.** A request is decided under the relay's own lock (its size and shape, the caps, the
nullifier or exit seen before, the desk rule, the CLI's check, the payer's floor, then the post); `relay_queue` more
wait and the rest are answered busy at once. `GET /relay/info` gives the payer, the bridge, the caps and the payer's
next signing key (`relay-payer-key`, kept per payer nonce).

**The posting rule.** Before the CLI posts, the record is written as `pending` (the "may have posted" mark) and
synced; a save that fails posts nothing. A clear refusal from the CLI puts the record and its counters back. Anything
else (no answer, a timeout, a stop) leaves it `uncertain`, and the same signed transaction is never posted again on a
guess. Each reconcile pass settles `sent`, `uncertain` and `stale` records from the chain: in a block, or the
nullifier spent, is `submitted`; a nonce the transaction carries spent by another one (still so `drop_confirm_blocks`
later) is `dropped`, its counters given back, and the claimer may ask again; with no hash known and both nonces moved,
a claim is `submitted` (a burn stays `uncertain`: the sender starts a new send-back if it did not apply). Only a record
whose transaction is in no block and whose nonces have not moved for `repost_after_blocks` blocks becomes `stale`,
which lets the claimer's next request post it again (at most `max_reposts` times; a stale record still settles if an
earlier post lands). A `pending` record found at a
start becomes `uncertain`. An empty account read never counts as "not spent": the payer's own account is read after
it, and the pass changes nothing unless that one reads.

**Files** (`<data folder>/claim_relay/`, all mode 600): `state.json` (`relayer.py`'s format), `relay.log` (one JSON
line a decision), `status.json` (what `status` shows as `jobs.claim_relay.relay`: listening, payer, records by state,
in flight, the payer's account last read, the start's checks, the last decision), `cli-home/` (the two links) and, only
while a CLI child runs, its `tx-*`, `out-*` and `err-*` files. Clients appear only as keyed tags, never as addresses;
no transaction bytes and no password are written anywhere.

**Events.** `step_done` every pass; an `alarm` when the relay stops relaying for lack of funds (`error`), a record
becomes `uncertain` or `stale` (`warn`), a state save fails, and when the start fails (once per distinct error).
`stop` closes the listener within a second (a CLI child is killed with its process group; its record settles by the
rule), and a `start` in the same daemon binds again.

## lez_light_client: the light-client follower job

`lez_light_client` runs `lc-follower` (`lez-bridge/attest/follower`) as a job of its own module (RFP-021 U3). The
follower's engine makes every decision; the module reads LEZ and sends through `lez_core`, and reads Ethereum through
`beacon_api_module`. Its daemon has `lez_core`, `beacon_api_module` and `lez_light_client` loaded (the `follower` role
under "As a service"). Every call of the module is listed in
[docs/rfp/LIGHT-CLIENT-SPEC.md](rfp/LIGHT-CLIENT-SPEC.md) §11.

```sh
$C call lez_light_client lc_configure '{"program":"<attestation program>","instance":"0x…","operator":"Public/<id>",
  "wallet":{"config_path":"<absolute path>","storage_path":"<absolute path>","password_file":"/srv/op/lez.pw"}}'
$C call lez_light_client lc_plan       # what it would do now, read only; the plan comes in lc_status and lc_step
$C call lez_light_client lc_run_once   # one cycle; with dry_run on, the planned step verified and simulated, nothing sent
$C call lez_light_client lc_start      # the loop on its own thread; refused while dry_run is on
$C call lez_light_client lc_status     # state, last cycle, last step, alarm and the plan
$C call lez_light_client lc_stop       # it finishes the step it is in (a send in flight is never cut), then stops
```

`lc_configure` takes one JSON object, refuses an unknown key and a password given as a setting, and is refused while
the job runs.

| Field | Meaning |
|---|---|
| `program`, `instance`, `operator` | the attestation program (base58), the instance id (0x + 64 hex), and the public account of the opened wallet that signs and pays (`Public/<id>` or `<id>`) |
| `wallet.config_path`, `wallet.storage_path` | the wallet `lez_core` opens |
| `wallet.password_file` | a file holding the wallet password, mode 600 or stricter; none means an empty password. It is read just before the wallet opens and goes nowhere else |
| `eth_finality` | `"finalized"`, the default and the only value: the program takes only a header the sync committee signed as finalized |
| `lez_confirmations` | LEZ's side of the finality depth: blocks to wait after a transaction is included before its result is read back and counted (default 0, at most 1000) |
| `dry_run` | default true: `lc_run_once` verifies and simulates the planned step, and `lc_start` refuses |
| `chain_id` | `beacon_api_module`'s chain (default: the instance's `evm_chain_id`; must equal it) |
| `beacon_deadline_ms` | the whole failover deadline of a beacon request (default 20000; 1000 to 600000) |
| `fee_params` | the sends' fee parameters, a JSON object (none: the wallet's) |
| `inclusion_polls` | status reads, 2 s apart, before an unseen transaction counts as failed (default 60; 1 to 1800) |
| `poll_s`, `finality_interval_s`, `max_defer_s`, `balance_floor`, `ws_margin_s`, `min_signers`, `period_margin_s`, `alarm_warn_h`, `alarm_page_h`, `alarm_emergency_h`, `alarm_stop_h` | as `lc-follower`'s settings, with its defaults (60, 1800, 300, "400000000", 3600, 470, 21600, 96, 48, 18, 6) and checks (`poll_s` at least 30, `min_signers` at most 512, warn ≥ page ≥ emergency ≥ stop); `lez-bridge/attest/follower/README.md` says what each does |

**Events:** `lc_state` (the job's state), `lc_step` (each step's result, the plan of `lc_plan`) and `lc_alarm` (level
and message). **Files**, in the module instance's persistence folder: `job-config.json`, `status.json`, `follower.log`
(one JSON object a line), `jobs/`, `committees/`, `tmp/` and `lock`; files mode 600, folders 700.

## Stop and upgrade

`$C daemon stop` stops every job first: the module's unload hook sets each job's stop flag and waits at most 2 s;
a call a job has in flight is failed by the host at once. Measured: 1 s with a job running, nothing left running.

To upgrade, stop the daemon, `install` the new package, start the daemon, load and `start` the jobs again; the config
is kept.

## As a service

`modules/lez_bridge_operator/service/` turns one role's daemon into a LaunchAgent (macOS) or a systemd user unit
(Linux). That folder has the templates (`launchd.plist.in`, `systemd.service.in`), the program both run
(`service-run.sh`), the installer (`install-service.sh`) and example role files (`roles/*.conf.example`).

**One daemon per role**, each with its own config dir, because `lez_core` holds one wallet per daemon:

| Role | Its session has | It comes up by | Its password |
|---|---|---|---|
| `watch` | `eth_rpc_module`, `lez_bridge_operator` | `autostart` of noop, probe, outbound_watch, outbound_prep | none: install refuses a `password_file` here, or a `claim_relay` that is set up (marked autostart or given its `relay` settings) |
| `relay` | `eth_rpc_module`, `lez_core`, `lez_bridge_operator` | `autostart` of `claim_relay`, the only job set up here | the payer wallet's, from the top-level `password_file` of the stored config (`configure`) |
| `follower` | `lez_core`, `beacon_api_module`, `lez_light_client` | the service's `lc_start` call (that module has no autostart) | the operator wallet's, from `wallet.password_file` of the stored `job-config.json` (`lc_configure`); none means an empty password |

The module stores every job it knows in `config.json`. A job never configured is kept with only its default
`interval_s`. Install counts a job as set up only when it is marked `autostart` or has settings of its own, such as
claim_relay's `relay` or outbound_watch's `gate`.

A password reaches a module only through the file named in that module's stored config. The module checks the file
and reads it when it opens the wallet. No plist, unit, service file, argv or environment holds the password or the
file's path.

**Set up a role once by hand:**
1. In a session of its own, start the daemon with `--detach`.
2. `install` the role's packages. The service installs nothing.
3. Load the module and `configure` (or `lc_configure`) the jobs, with `"autostart": true` for the operator's
   (`"dry_run": false` for the follower).
4. `daemon stop`.

Then write a role file and install:

```sh
cp modules/lez_bridge_operator/service/roles/watch.conf.example watch.conf   # set LABEL, LOGOSCTL, CONFIG_DIR
modules/lez_bridge_operator/service/install-service.sh print watch.conf      # every file it would write, in full
modules/lez_bridge_operator/service/install-service.sh install watch.conf    # the same, then asks for "yes"
modules/lez_bridge_operator/service/install-service.sh status watch.conf
modules/lez_bridge_operator/service/install-service.sh uninstall watch.conf  # --logs removes the logs too
```

**The role file is `KEY=VALUE` lines, read literally and never sourced.**
- Required: `ROLE`, `LABEL` (reverse-DNS, e.g. `local.lez-bridge.watch`), `LOGOSCTL` and `CONFIG_DIR`.
- Optional:
  - `SERVICE_HOME`: the daemon's HOME; default yours.
  - `TMPDIR`: default your shell's, else the macOS per-user folder.
  - `THROTTLE`: seconds between restarts, default 30.
  - `STOP_TIMEOUT`: SIGTERM to SIGKILL, default 30.
  - `STEP_TIMEOUT`: default 120.
  - `STEP_RETRY`: default 300.
- Any other key is refused, a `PASSWORD=` line included.

**What runs, on every start** (`service-run.sh`):
1. It starts `logosctl --config-dir <dir> daemon start` in the foreground and waits for `daemon status`.
2. It runs the role's steps: `module load …`, then for the watch role `call eth_rpc_module set_network_scope both`,
   and for the follower `call lez_light_client lc_start`. logosctl 0.4.0 has no autoload, so the loads happen on
   every start.
3. It waits on the daemon.
4. A step that fails (an exit other than 0, or an answer with `"success":false`) is logged as `STEP FAILED` and
   tried again after `STEP_RETRY`, with the daemon kept up.

**Stopping and restarts:**
- **The service manager stops it:** `launchctl bootout`, `systemctl --user stop` or an uninstall. The wrapper then
  runs `daemon stop`: the modules stop their jobs, which takes about 1 s.
- **The daemon dies:** a crash, `kill -9`. The job exits 1, and launchd (`KeepAlive` on a failed exit,
  `ThrottleInterval`) or systemd (`Restart=on-failure`, `RestartSec`) starts it again after the throttle.
- **The daemon exits cleanly by hand:** `logosctl daemon stop`, or a plain `kill`, which is a clean shutdown too. The
  service then stays stopped until `launchctl kickstart gui/$UID/<label>`, `systemctl --user start <label>` or the
  next login.

**Files:**
- The plist or unit: `$HOME/Library/LaunchAgents/<label>.plist` or `$HOME/.config/systemd/user/<label>.service`.
- In `<config-dir>/service/`:
  - a copy of `service-run.sh`;
  - `service.conf`, the steps;
  - `ctl`: logosctl with the service's config dir, HOME and TMPDIR. A client with another `TMPDIR` cannot reach the
    daemon, because the sockets live there. For example `<config-dir>/service/ctl call lez_bridge_operator status`;
  - `logs/service.log`, the service's own lines (moved to `service.log.1` at a start once past 1 MiB);
  - `logs/console.log`.
- The daemon still logs to `<config-dir>/logs/daemon.log`.

**Install refuses**, with the fix each time:
- an unknown key, a bad label, a relative path, or a number out of range;
- a logosctl that is not executable;
- a module that is not installed in the session;
- a daemon that holds the session now;
- a `TMPDIR` too long for the socket paths;
- a stored config missing or not fitting the role;
- a password file that breaks the module's own rules:
  - **`lez_bridge_operator`** (`secret.rs`): it must be a regular file, not a symbolic link, owned by you, and
    neither readable nor writable by its group or others;
  - **`lez_light_client`** (`job.rs`): its group and others may have no access at all;
- a plist or unit with that label it did not write, such as another of your agents. Install and uninstall leave
  those alone.

**On macOS, everything must be on the internal disk.** launchd jobs cannot read external volumes: on our test machine,
a path on one fails with "Operation not permitted". `~/Desktop`, `~/Documents` and `~/Downloads` are
privacy-protected the same way. So install refuses a logosctl, a session, a module folder, a HOME or TMPDIR, a
password file, or any path in the stored config (wallet files, the relay's CLI, the prep binaries) that resolves
there after `realpath`. A checkout on an external disk is fine, because the service runs its own copy of
`service-run.sh` from the session.

**When it runs:** a LaunchAgent starts at login. A systemd user unit starts at login, or at boot once
`loginctl enable-linger <user>` is set.

**Tests:** `python3 -I -B modules/lez_bridge_operator/service/test_install_service.py` runs offline:
- the templates for each role, checked with `plutil` and `systemd-analyze` where present;
- a refusal for each case above;
- install and uninstall through a fake launchctl and systemctl;
- `service-run.sh` against a fake logosctl: readiness and steps, a retried step, SIGTERM during a step and while
  waiting, `kill -9`, and a clean exit.

## Known limits

- `lez_core` answers 0 (block height) or nothing (account reads) when no wallet is open, not an error. The jobs must
  treat both as errors; the `probe` test job still reports a 0 height as fine (being fixed).
- The Logos blockchain node is read over its HTTP API by the outbound jobs: `blockchain_module` runs a whole node in
  process, which an operator box with a node already running does not need.
- `outbound_prep` reads the LEZ blocks from the sequencer's JSON-RPC itself (`getBlock`, `http://` only): `lez_core`
  0.8.1 answers block reads only for an in-process sequencer. It gets no call from this job.
- `outbound_prep` runs the executor as the operator's binaries (above), not in process, and the operator builds them
  from this repository until the catalog step (U10) ships them as packages.
- `claim_relay` co-signs and posts through the operator's `lez-bridge relay-cosign`: no `lez_core` call (0.8.1, PR
  #90) takes a transaction someone else signed, adds a fee payer's signature or submits given bytes; its sends build
  and sign their own transactions inside the wallet.
- `claim_relay` reads whether a transaction is in a block (`getTransaction`) and the chain's identity (`getChannelId`,
  `getBlock [1]`) over the sequencer's JSON-RPC: `lez_core` 0.8.1 has no such reads.
- `claim_relay`'s listener is its own HTTP server on loopback; the public edge stays the RPC filter.
- `lez_core` holds one wallet per daemon: the payer's, once `claim_relay` opened it. Any module in the same daemon that
  calls `lez_core` could send from the payer: run the relay in a daemon of its own.
- One relay per payer and bridge (one `claim_relay` job per daemon), as with `relayer.py`. `relayer.py --release` is
  not ported (the posting rule above replaces it).
- **The service** (above):
  - The relay and follower roles were rendered and checked on the test machine but not run under launchd. The relay waits
    for a bridge on a chain.
  - The systemd unit is tested offline only, not run on Linux yet.
  - The steps are fixed per role. A setting made by a hand call that its module does not store (e.g.
    `eth_rpc_module patch_chain_endpoint`) is gone after a restart.
  - A failed step keeps the daemon up and retries. `service.log` and `status` show it.
  - Install reads stored configs from the default `<config-dir>/data` only, not from a `dirs.data` moved in
    `daemon/config.yaml`.
