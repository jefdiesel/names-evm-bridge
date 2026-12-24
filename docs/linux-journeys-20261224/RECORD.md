# LEZ Bridge modules on Linux: headless Basecamp journeys (RFP-022 Sup2)

**Result: 13 of 13 journeys pass on Linux x86_64**, the same 13 that pass on macOS. Nothing failed in the modules. No module crashed on this old CPU (no signal 4).

- Date: 2026-12-24. Final run 11:24:37 to 11:33:13 UTC.
- Script: `scripts/run-journeys-linux.sh`, run as `KIT=<kit scripts folder> scripts/run-journeys-linux.sh modules all` (the run used an archive of commit 56847771's `modules/`).
  - After the final run, only comments in its header changed (the result-line wording and the "Needs" list).
  - Later the same day, five lines that took a first line with `| head -1` were changed to `| sed -n 1p`, which reads to the end (the repository's pipe check, `lez-bridge/scripts/test-pipe-readers.sh`, refuses a reader that exits early). They pick the same line, so the run would be the same.
  - The copy that ran has md5 `78a35392e0c0878cb559a8e57c4560c4`; this copy has `31cd88da251a19d4c53916629b5ea9dd`.
- Logs: `logs/` in this folder.

## Box

| | |
|---|---|
| CPU | Intel Core i7-4578U (Haswell, 2014): 2 cores, 4 threads, 3.0 GHz. Has AVX2 and BMI2, **no ADX**. |
| RAM | 16 GB |
| Host OS | Ubuntu 22.04.5 LTS, kernel 6.8.0-149, glibc 2.35 |
| Runtime | Ubuntu 24.04 Docker container (glibc 2.39). The portable Basecamp bundle needs glibc 2.38 or newer, so it can't run directly on 22.04. `/nix` is mounted read-only. The container uses Docker's default network, so the inspector port never leaves the container. |
| Tools | Docker 29.1.3, Determinate Nix 3.25.0 (Nix 2.35.6) with the Logos binary cache, node 22.23.5 |

## What ran

| Item | Version and source | Identity |
|---|---|---|
| Module source | `git archive 56847771` of `modules/lez_bridge`, `modules/lez_bridge_ui`, `modules/journeys`, `modules/fixtures` | Same git trees as the Mac run's commit `e66aaad`: lez_bridge `0d2ce52a`, lez_bridge_ui `7faa44fe`, journeys `84b99404` |
| `lez_bridge` | 0.1.0, linux-amd64, `nix build .#lgx-portable`. Build id: commit 5684777, built 2026-12-24T10:52Z | lgx sha256 `8306418b3f5fdc0681a4d645a1fd771c6d481ccff5c24034eac686e471dd89ed` |
| `lez_bridge_ui` | 0.1.0, linux-amd64, `nix build .#lgx-portable --override-input lez_bridge path:…` | lgx sha256 `e441ecca2a213fd8d813369ab3b5be70670f12a19514800a8006d4c9b90300d4` |
| `eth_rpc_module` | 0.2.1 from the official Logos catalog (`logos-co/logos-modules-release`, tag `eth_rpc_module-v0.2.1`), signed by Logos | lgx sha256 `727b9b8b319742e69d2d8ba3acc688d00f31cf37e9fdcb7114a2dbb553184f8b` (matches the catalog index). Its assets hash `d2d0115d…` matches the Mac's copy, which is an unsigned darwin-arm64-only build. |
| Basecamp | 0.4.2, `github:logos-co/logos-basecamp/0.4.2` (12e35064) `#bin-bundle-dir-inspector` | `/nix/store/0i2am13dnwbfnxsz65j2xpqwkd4kbzdd-logos-basecamp-bundle-0.4.2` |
| Inspector framework | same flake, `#logos-qt-mcp` | `/nix/store/lpix42rll304gr52s5y0bjg3iay9k18b-logos-qt-mcp` (its `framework.mjs` is identical to the Mac's) |
| Compositor | sway 1.12, headless, pixman renderer | `nixpkgs#sway-unwrapped` |
| Headless kit | The copy the Mac job uses: Alisher's basecamp-headless-kit plus `showtext`, `fittext` and `dump` in `journey.mjs`. Upstream 63fdb51 lacks those commands, which the journeys use. | sha256 of `journey.mjs` `4160c008…`, `bc-run.sh` `b66c2bbf…`, `resize.sh` `fb43079b…`, `ui.mjs` `562df967…` |

The two lgx files were built once (302 s, 10:52 to 10:57 UTC) and reused for every later run.

## Journeys (final run, a fresh work folder, `all` step end to end)

| Journey | Linux | Mac (latest 13/13, its run at 09:51 UTC) |
|---|---|---|
| 00-open | PASS 20.1 s | PASS 20.1 s |
| 01-overview | PASS 18.1 s | PASS 27.1 s |
| 02-registry | PASS 18.6 s | PASS 26.3 s |
| 03-deposit | PASS 22.5 s | PASS 32.9 s |
| 04-claimfile | PASS 19.3 s | PASS 20.2 s |
| 05-redeem | PASS 25.0 s | PASS 26.7 s |
| 06-holdings-exits-recovery | PASS 10.7 s | PASS 17.0 s |
| 07-settings | PASS 24.7 s | PASS 27.9 s |
| 08-admin | PASS 25.8 s | PASS 26.7 s |
| 09-layout (includes a resize to 900x800) | PASS 19.7 s | PASS 27.9 s |
| 10-r2-stored (seed: stored deposits) | PASS 20.9 s | PASS 34.6 s |
| 11-redeem-blocks (seed: LEZ block cache) | PASS 25.5 s | PASS 49.0 s |
| 12-eth-module (loads eth_rpc_module) | PASS 35.2 s | PASS 31.9 s |

`JOURNEYS-DONE ok pass=13 fail=0`

The times are wall time inside each journey. They depend on live Sepolia and LEZ reads, so they aren't a speed comparison.

An earlier run (`logs/first-pass/`) also passed 13 of 13.

In the final run's 12-eth-module, the module reported `{"loaded":true,"chain_configured":true,"chain_id":11155111,"status":"ready","head_block":12402680}`, and the registry read through it had no problems.

The QML logs have the same kinds of lines as the Mac's. The bridge's one warning, `Timeout waiting for replica: "names"`, comes from the optional Names module, which isn't installed in either run. It appears 10 times in the 13 Linux runs and 12 times in the 13 Mac runs.

## Total time (final run)

| Step | Time |
|---|---|
| lgx (reuse and check) | 1 s |
| tools | 6 s |
| container start | 1 s |
| setup | 2 min 7 s |
| journeys | 6 min 21 s |
| **Whole `all` run** | **516 s** |

The one-time lgx build took 302 s more. Building the Docker image the first time took 46 s.

## What failed on the way (setup and script, not the modules), and the fixes

1. **The script's own lgx check was wrong.**
   - What happened: after the build it said `LGX-DONE FAIL logos-lez_bridge_ui-module.lgx has no linux-amd64 variant`. The check read the manifest's `main`, and a QML package has `"main": {}`.
   - Fix: the check now reads the package's `variants/` folder. Both files do have `variants/linux-amd64`.
   - Log: `logs/build/build-console.out`.

2. **Basecamp refused the signed eth_rpc_module in the setup run.**
   - Log lines (`logs/setup-attempts/`):
     ```
     PackageCoordinator: not installing "eth_rpc_module" : "Basecamp is still checking who signed it."
     package_manager_ui install failure for "eth_rpc_module" : "Basecamp did not approve this (failed), so nothing was changed."
     ```
   - Three tries:
     1. Fresh profile, onboarding showing. Refused. The log never showed Logos's reserved names being read.
     2. Setup run started past onboarding (`onboarding.ini`, `completed=true`). The names were read (`names only Logos may publish under: 103`), but the install was still refused, so this change alone did not fix it.
     3. Same, and the installer also waits until the confirm button is enabled before pressing it. The gate read `Install 'eth_rpc_module' v0.2.1, signed by Logos.` and the install went through. It has worked every time since.
   - Why, from reading the Basecamp 0.4.2 source, not tested one change at a time:
     - The installer fired the button's `clicked()` while the button was disabled (`enabled: !resolutionPending && !trustHolds`), which a person can't do.
     - `PackageCoordinator::whenLogosNamesRead` says the names can't be read before onboarding has picked a download source. That is likely why try 1 also needed the onboarding change; the button wait alone was never tried.
   - Both changes are kept. Basecamp writes the same `onboarding.ini` itself for any profile that already has modules, so the journey runs get the same state either way.
   - The Mac never met this because its eth_rpc_module is an unsigned local build. Our two modules are unsigned and installed at the first try every time.

3. **Planned for, not a failure:**
   - The kit's Linux `bc-run.sh` sets no HOME, and the bridge keeps its files in `$HOME/.config/logos-lez-bridge`. The script gives each run its own HOME (with `XDG_DATA_HOME` inside it), copied from the setup run's HOME, plus the journey's seed files. That matches what the Mac kit's `PROFILE_HOME` does.
   - The kit's 60 s start wait is extended to 240 s (`START_TIMEOUT`). No start needed it.

## Old CPU (no ADX)

No module died with signal 4 in any run.
- How Basecamp logs that crash: taken from a known one on the second Linux box, where rln_lez_module died: `FATAL: module 'rln_lez_module' crashed (signal 4)`, `Module process crashed: rln_lez_module`, `the module process died on signal 4`.
- The script's per-run check (`signal 4|SIGILL|Illegal instruction|crashed|exited with code`) matches that wording. It found 0 lines in every run.
- A second grep of the 13 final `run.log` files (`crashed|signal N|died on signal|Failed to load module|Module process`) also found 0. Every one of them shows `Module loaded: lez_bridge` and `Module loaded: eth_rpc_module`.

lez_bridge, lez_bridge_ui and eth_rpc_module all loaded and answered on this CPU. The known ADX crash is in rapidsnark code (blockchain_module, rln_lez_module). None of these three modules uses it, and no run loaded those two modules.

## Linux bugs found in the modules

None.

One Basecamp note, not Linux-specific and not ours: in a fresh profile, a signed local package went through only after onboarding was marked done and the confirm button was pressed once enabled (see above).

## Not exercised

- `RUNTIME=host`, for a box with glibc 2.38 or newer, including its sway clean-up. Only the docker path ran.
- A fresh build and the corrected variant check in the same run. The check was fixed after the one build and then run on the built files (`LGX_DIR`).
- The node fallback (a `nixpkgs#nodejs_22` build when the host's node isn't in `/nix/store`) and the `BASECAMP_BUNDLE`, `QT_MCP`, `SWAY_BIN` and `ETH_RPC_LGX` overrides.
- An outside rerun: the script needs a kit copy whose `journey.mjs` has `showtext`, `fittext` and `dump`. Those aren't in the public kit yet.

## Housekeeping

- Everything on the Linux box is in one work folder.
- The Docker image `lez-bridge-journeys-rt:24.04-u<uid>` (385 MB) is kept for the next run. The container is removed at the end of each run.
- Nothing else on the box was touched: no other user's processes and no other run folder. No containers existed on the box when this work started; the expected `node-pr19` was already gone.
- The Mac test machine was only read; an empty folder made there by mistake was removed at once.
- Nothing was pushed. No keys, wallets or passwords were used. The journeys used their public seed files only.

## Files in `logs/`

| Folder | Contents |
|---|---|
| `final-run/` | Console (`console.out`), the step logs (`lgx`, `tools`, `setup`, `journeys`), and `results/`: per journey `.log`, `.start.log`, `.qml-log.txt`, `.result.json` and screenshots, plus `SUMMARY.txt` |
| `first-pass/` | The first 13/13 run: journey logs, plus the setup and journeys consoles |
| `build/` | Console of the run that built the lgx (nix output, then the wrong variant check), and `SHA256SUMS` |
| `setup-attempts/` | The two refused eth_rpc_module installs: console and `run.log` lines for each, plus the onboarding screen from the first try |

The run folder's path is replaced with `<run-dir>` in the logs. `/work` is the run folder as seen inside the container.
