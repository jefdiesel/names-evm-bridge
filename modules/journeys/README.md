# Basecamp headless journeys for the LEZ Bridge app

Each `NN-name.journey` drives the LEZ Bridge mini-app in an isolated Basecamp 0.4.2 (Alisher's headless kit, Mac port). The journey language is documented at the top of the kit's `journey.mjs`. Journeys only read, plan and check: they never sign, send, deposit, claim or burn.

- On a Mac: the kit's Mac port with a job script that isn't in this repo. On Linux: `scripts/run-journeys-linux.sh`.
- `# seed-positions: seeds/<file>.json`: the script starts that journey on a copy of the saved test profile with the file as the bridge's stored deposits (`~/.config/logos-lez-bridge/positions.json`). Seeds hold public chain data only: every `"secret"` is empty, and the script refuses a seed that has one.
- `seeds/r2-positions.json`: two real public 0.01 ETH deposits read from Sepolia logs (sepolia-demo-v2 leaf of commitment a50e0f44…, v5 leaf 0 dbba6fdb…) and one v4 record whose commitment is not on chain.
- `# seed-lez-blocks: seeds/<file>.json <cache file name>`: the script starts that journey on a copy of the saved test profile with the file as the bridge's LEZ block cache (`~/.config/logos-lez-bridge/lez-blocks/<cache file name>`). Public chain data only.
- `10-r2-stored` and `11-redeem-blocks` were made while v5 was the default and its test network ran (shut down 2026-12-26): kept as a record, they can't pass now.
- `seeds/r7-v5-lez-blocks.json`: v5's bridge-blocks cache read by hand from the bridge test network on 2026-12-20: blocks 11598..199677 were read, and the 36 that name v5's config PDA are kept (blocks 11617..49561, raw bytes as hex).

## `fake/` and `live/` (2026-12-27)
- `fake/NN-*.journey`: whole journeys (deposit, private claim, private burn, payout) and every state a stranger can meet, against **played** chains, wallet, operator and payout service (`fake/backend.mjs`, loopback only, no keys, no real money). The module, its Merkle paths, checks and screens are the real ones; proofs are not made. `include`, `fake`, `checkfake`, `clickid`, `sendrequest` and `reopen` are additions to the kit's journey language. A private transfer happens in the Names app and is not covered here.
- `live/40-public-testnet.journey`: the packaged app on Sepolia and the public Logos testnet, read-only, against v8. It must refuse a deposit (v8 checks proofs with RISC Zero 3.1.0).
- `live/41-v9.journey`: the same on v9, with no settings at all, as a fresh install opens (`# real chains: built-in`). Deposits are open exactly while the light client keeps up, and otherwise the reason is said; the missing payout service is said.
- `live/42-earlier-bridge.journey`: the same on the settings and stored deposits of a computer that used v5 (closed since): the app opens on v9, Move ignores the old deposits, and they are listed as made on a closed bridge. `# positions: <file>` starts a `fake/` or `live/` journey on stored deposits.
- `live/43-light-client-current.journey`: v9 while its light client keeps up: no page says late, stopped or closed. It fails at once when the light client is late, so it isn't part of a set.
- `live/44-no-ethereum.journey`: no Ethereum server in reach. It needs the three servers' names sent to 10.255.255.1 in the test container's /etc/hosts first (never on a real computer).
- `fake/70-keyboard`: Tab in Settings, the page follows. `fake/71-current-by-itself`: the open app follows the light client late, current, late, current, nothing pressed.
- `fake/72-half-hidden`: the mouse on controls half below the fold: the page stays under the hand (up to 0.2.7 it moved). `halfpress` scrolls so that the fold cuts the control, presses the half that is left, and fails when the page moved.
- `fake/73-tab-key` (Linux only): the real Tab key, pressed through the compositor. `fake/74-may-wait`: the line before a deposit that it may wait a day or longer.
- `fake/66` to `fake/69` (2026-12-30): the light client late and then lost; a comma in an amount, and a form changed after its plan; damaged claim files; the app closed each time the wallet has been asked.
- The wallet's questions can come in either order: approve one kind with `fake act/approve {"kind":"secret"}`.
- On Linux: `scripts/run-journeys-linux.sh <modules dir> lgx`, `setup`, `standin` (the played wallet), then `fake`; `JOURNEYS="66-light-client-lost live/41-v9"` picks some. `kit/journey.mjs` is the kit's player with this app's commands.
- `live/make-deployment.py`: writes a deployment file from the chains for a new bridge (its LEZ program and config account, and the gate). It gave v8's file. A new bridge needs that file only: put it in `rust-lib/deployments.json` and change `default`.

## `names/` (2026-12-31): the bridge pages of the Names Wallet
- For each new bridge version: install it over the released one in a test Basecamp, copy the installed Names Wallet beside it, `seed.py <deployments.json> <positions.json>` (made-up receives and send-backs, no key in them), then `KIT=<kit> node press.mjs <out> '<seed line>'`.
- It presses Save and Remove for an address, Remove for a receive and a send-back, "Claim now instead", and "Make the proof" without a helper (the by-hand answer). Names 0.26.7 opens no release-fee sheet, so those two calls go through its own `bridgeCall`.
- `rust-lib/testdata/kept-calls.json` is the list the unit tests compare with.
