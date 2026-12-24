# Accredited checkpoints: the outbound anchor on LEZ committee signatures (prototype)

Branch `seqsig-accredited`, 2026-11-18. Option (b1) of the private study SEQUENCER-SIGNATURES-STUDY.md
(proposal folder, untracked on main; its "Corrections (prototype)" section lists what this work found
wrong in it). Private: not on the export list.

State of each part, in `DESIGN.md`'s terms:

| Part | Where | State |
|---|---|---|
| Native verifier `l1sig_core` | `lez-bridge/l1sig/` | (2) tested in unit tests: 33 Rust tests in 5 files, among them a REAL 3-of-4 endorsement at the channel's real threshold on real public-testnet posts |
| Python reference and fetcher | `lez-bridge/l1sig/tools/` | (2) tested offline: 16 tests in fixture mode; the fetcher also ran LIVE, read-only, once (section 2) |
| Update guest, aux guest, executor host | `lez-bridge/methods/outbound_guest_l1sig/`, `lez-bridge/methods/l1sig_aux_guest/`, `lez-bridge/outbound-l1sig/` | (2) built and run in the executor on the build host, 2026-11-19 (no proof, no chain): `RUN-AFTER-3AM.txt` steps 1–2; cost in section 7 (falsifier 5 exceeded at full blocks) |
| Gate `L1SigGate` | `vault/src/L1SigGate.sol` | (2) tested in Foundry with a mock verifier: 27 tests (21 + 6 that feed it the exact journal bytes the Rust code commits) |
| A chain run | none | (4) not started: no anchored chain with a committee we can use exists |

## 1. The trust statement

An outbound update ending at LEZ block N counts when **a quorum of the channel's accredited committee**
endorsed N, as the committee lineage the gate followed names that committee. "Endorsed" means: at least
the committee's configuration threshold of distinct keys signed Logos Blockchain (L1) channel-inscription
transactions on a run of posts that starts at the gate's last checkpoint and carries N or builds on it.
It is **bounded by the vault's caps, the contest window and disputes**.

It is **not** "bounded by stake". On today's public testnet each of the four keys stakes exactly the
minimum, and nothing slashes a forgery that is shown only to Ethereum.

## 2. Real data (read 2026-11-18, read-only)

Through an ssh tunnel to the Basecamp node on the build host (Logos Blockchain 0.3.4), GETs only, one
request a second: `GET /channel/0101…` and 35 ranges of `GET /cryptarchia/blocks?slot_from&slot_to`
covering finalized slots 3,292,000–3,465,000 (about two days; the node serves history back to at least slot
300,000). A second scan further back was refused by the session's permission check and not retried.
Fixtures: `testdata/node-answers/channel.json` (the real answer), `testdata/testnet-0101-scan.json` (every
post, compact), `testdata/testnet-0101-run3.json` (the shortest run reaching all four keys, full bytes).

- **Channel state.** The field names match the reconstructed fixture exactly (`accredited_keys`,
  `configuration_threshold`, `tip_message`, `config_tip_hash`, `tip_slot`, `tip_sequencer`,
  `tip_sequencer_starting_slot`, `posting_timeframe`, `posting_timeout`, `transfer_threshold`). The config
  tip is `bff14f49…7e35`. Tests that changed: the witness files and journal vectors (the committee's
  config id is now real), nothing else.
- **211 posts**, LEZ 82793–83003, 3,970 L1 blocks. One MsgId chain, **no break**; LEZ prev-hash chain, no
  skip; **no parent used twice**; every LEZ hash recomputes.
- **All four keys post**: 62, 56, 47 and 46 posts. No key is mostly silent. Turns are irregular (not
  0→1→2→3: timeouts move the turn), 1–16 posts per turn, 28 turns.
- **Posts to collect 3 distinct endorsers**, from each starting post: median **16**, mean 16.0, p90 25,
  max 34, min 3 (185 of 211 starts reach 3 before the window ends). In L1 time: median 2,692 slots
  (~45 min), p90 4,378 (~73 min). So the earlier 6-post run reached only 2 because turns are long, not
  because a key is silent.
- **An outage**: between the post at slot 3,329,031 and the next live posts at slot 3,495,087 (166,056
  slots, about 46 h) the channel carried two posts (one is LEZ 83003, posted 24 h late). During such an outage no endorsement can be collected (liveness) and no fork
  alarm can be raised (section 4).
- **Transaction sizes**: median **891 bytes** (empty block, 714-byte inscription), 1,286 bytes for 20 posts,
  max 3,852. Block payloads: 185 below 1 KB, 25 between 1 and 2 KB, one of 3,675 bytes.
- **Double posts (falsifier 1)**: none, but finalized L1 data cannot show them: L1 never includes two posts
  with one parent on one branch. The window had **727 uncle headers** (orphaned L1 blocks, about 18 %);
  their bodies may hold the posts that matter, and were not fetched. Falsifier 1 stays open: it needs the
  bodies of uncle blocks or a mempool watcher.
- **Config ops / multisig JSON**: no opcode-16 op whose payload's `channel` field matched the channel; the
  scan kept no raw blocks, so an op whose field is spelled otherwise would have been missed. (The study's
  raw sample of 441 L1 blocks had no opcode 16 at all.) The multisig proof's JSON shape is still unverified.
  The scan of the channel's whole history was refused; `RUN-AFTER-3AM.txt` step 6 leaves it to the owner,
  and `scan` now records every config op of any channel raw.

## 3. What is verified

In the update guest (`outbound_guest_l1sig`, written, not built):
- Everything the TrustedTip guest checks for the batch.
- A run of L1 posts that **starts at the gate's last checkpoint**: its first post names `start.parent` (the
  MsgId of the post that carried the last applied update's end block), and the fold starts at that block
  (taken from the TrustedTip input, never from the witness).
- Every later post names the previous post's MsgId. The run is folded as an honest sequencer folds the
  channel; it must reach N (id and hash from the TrustedTip run).
- Endorsements: posts at or after N's, each signed (Ed25519 `verify_strict` over the Blake2b-256
  transaction hash) by a committee key, each extending, each key once; at least the threshold.
- An era boundary may sit inside the run (`next_era`, `Post::switch`); the MsgId does not depend on the
  era, so the chain links across it.
- Committed: committee, channel, era and last era with its endorsers, N, the run's hash and length, the
  start, the LEZ timestamps of N and of the earliest counted post.

In the aux guest (`l1sig_aux_guest`): a rotation (a config op on the committee's config tip signed by
exactly its threshold), a checkpoint (the same endorsement statement on its own), one signed post (kind
4), and the old two-post equivocation (kind 2, no longer a gate contest).

At the gate (`L1SigGate`): committee, channel, era, start equal to its own; no counted key ejected; the
published run hashes to the proof's run hash; the vault's own checks simulated; the window; rotations;
disputes and their resolution; era rotation.

## 4. The forged-parent attack, analysed

**Before:** T colluding keys could sign a run from a made-up parent and stay silent on the real chain:
never contested.

**Continuity (implemented).** Every run must start at the gate's checkpoint, a MsgId the gate already
accepted. **Is the attack still possible? Yes.** The colluders fork at a real post X at or after the
checkpoint: their child F of X carries made-up LEZ blocks and they endorse it. What changes:
- X is a real L1 post, so L1 has (or will have) a real child R of X, posted by whoever held the turn.
- The submitter must **publish the whole run** (MsgIds, signer indexes, counted flags) in `submit`'s
  calldata, bound by the proof's run hash. Without that, the forged posts would stay inside the proof's
  witness and nobody could contest them.
- **Fork alarm** (implemented, aux kind 4): anyone presents R, a committee key's signed post at a parent
  inside the pending run, other than the run's post there.
  - If the run's post at that parent is a COUNTED post by the same key, that key signed two children of
    one parent: it is **ejected** (by key bytes, for good) and the update is cancelled if it lost its
    quorum. Attributable, final.
  - Otherwise the gate opens a **dispute**: no submit, no finalize, no rotation.

**What a fork alarm cannot do.** Without an L1 finality proof, nothing on Ethereum can tell which child of
X is on L1. With f ≥ T colluders and the honest keys n − f < T, the honest side can never assemble a
quorum, and the colluders can always assemble one for their branch. Two rules make this exact:
- To catch a forgery by T colluders, a contest must succeed with the honest keys alone: at most n − T
  signers (1 of 4 on the testnet).
- To stop f ≤ T − 1 griefers from cancelling honest updates, a contest must need at least T signers.
- Both need T ≤ n − T, which a strict-majority threshold rules out. **No signer count works for both.**

The implementation takes the detection side and bounds the griefing:
- **One alarm is enough to open a dispute**, so a forgery that branches off the real chain is caught by
  anyone holding the real child of the fork point.
- **Each key's post can raise at most one fork alarm per committee epoch** (`AlarmSpent`). Anyone can
  submit any key's post, and the budget is spent whatever the outcome; the epoch moves only on a
  rotation, so without rotations it is a lifetime budget. Griefing is bounded by n disputes per epoch
  (one per committee key), not T − 1.
- **Resolution** needs a deep checkpoint (section 5). For a forgery by T colluders, they can produce one
  for their branch and the dispute resolves their way: the forgery still applies, but **publicly and
  at least `L1_FINALITY_BOUND` plus the window late**, time for the vault's freezer to act.
- Not caught at all: a fork at the current real tip during an outage. The real child appears only when
  an honest post lands; the observed ~46 h outage exceeds today's 24 h window.

What remains for (a): **T colluding keys can still forge. They can no longer do it silently, and they
cannot do it faster than L1 finality plus the window, as long as one honest key posts during the window
and someone watches.** Real defeat needs an L1 finality proof (#1129 or a light client) or slashing on
evidence (#1130).

## 5. Halts made recoverable

**Before:** a conflicting quorum at the pending height halted the gate for good. An L1 reorg can make an
honest quorum endorse two blocks at one height, so anyone could halt the gate with no one misbehaving.

**Now:** a conflicting quorum (aux kind 3) opens a **dispute**. `resolve` ends it, at least
`L1_FINALITY_BOUND` after it opened, with a **deep checkpoint**:
- from the gate's checkpoint;
- the threshold of active keys;
- every counted post at least `L1_FINALITY_BOUND` later in LEZ time than N, and none in the future.

The pending update is kept with a fresh window if the deep checkpoint names its hash (and its anchor
becomes the deep checkpoint's post: after a reorg the surviving lineage can carry the same block N in
another post), else it is refuted.

**Re-anchor.** If an update was applied unchallenged and its anchor post is later orphaned (the same
block N re-posted on the surviving lineage), no honest run can start at `checkpointMsg`. `reanchor`
takes a deep checkpoint from the PREVIOUS checkpoint to the same block through another post and moves
the checkpoint there (a pending update that started at the orphaned post is dropped). If the orphaned
update's block itself is not on the surviving lineage at all, there is no recovery path: the vault has
already applied it. That is what the contest window must prevent; it is the residual of L1 reorgs deeper
than the window.

Why this resolves a benign reorg: after a reorg settles, honest keys build only on the surviving branch.
The orphaned branch gets no new honest endorsements, and fewer than T colluders cannot add a quorum.
Once more than the L1 finality bound has passed in LEZ time, only the surviving branch can be deep.

What still halts for good:
- a deep checkpoint of ANOTHER hash at an already resolved height (two deep conflicting quorums: the
  threshold misbehaved);
- a second config op on one config tip.

What remains for (b):
- **LEZ timestamps are the sequencers' word.** A quorum (T keys) can backdate or postdate them, but that
  is the trust assumption already.
- A dispute nobody can resolve (no side reaches a deep quorum) stays open. That is safe and stuck.
- The gate is stopped for at least the L1 finality bound per dispute, and the next update's prefix grows
  with every hour it is stopped.

## 6. Era change (implemented: a proven path, no admin)

An update whose run crosses an era boundary carries `last_era` and the endorsers who signed in it. If
those are the threshold of active keys, applying the update moves the gate's `era` to the new fork
digest and keeps the old one as `prevEra`. Rotations are then read in the new format, and a run may start
in `prevEra` if it ends in `era` (the posts right after the boundary are still in the old format). Honest keys sign only in the L1's
current format, so a quorum in a new format is the same evidence as any update.

What remains for (c):
- **Only the fork digest may change.** A change of the transaction codec itself (field layout, the op
  encoding) needs new guest code: a new image, a new gate.
- If an era changes while the gate cannot collect a quorum in the new format, it stalls until one exists.
- I did not add an admin path. A bounded admin path (for example an owner who can only set `era` to a
  digest that a later quorum then confirms, with a window) is the owner's decision.

## 7. Cost, from real sizes

**Falsifier 5 is exceeded on a batch with full blocks (MEASURED 2026-11-19).** The update guest, in the
executor on the build host (no proof), over 43 posts of real public-demo-chain blocks LEZ 4486..4528
(786,511 block bytes, 795,498 transaction bytes) with SYNTHETIC endorsements at T = 3: **102,683,437 user
cycles, 223 segments** at po2 19; TrustedTip on the same batch 3,740,093; **difference 98,943,344 cycles,
about +215 segments** against the falsifier's +20. The endorsement check alone was 97,738,105 cycles. Log:
build host `fix-1119/seqsig/logs/2-update-t3.log`; commands: `RUN-AFTER-3AM.txt` step 2.

Why: the batch is not made of empty blocks. Blocks 4486, 4487 and 4495..4499 are 99,627 bytes each and
4494 is 58,687: these eight hold 756,076 of the 786,511 bytes. They sit in the unsigned prefix between the
gate's checkpoint and N, which continuity requires the guest to walk, and every byte of every post is hashed
(below). The cost per byte, 122.9 cycles gross, is what the per-byte figures predict; the estimate was wrong
mostly in its sizes (its SHA-256 rate was also low: 63 cycles a byte measured, 45 guessed).

**What the estimate assumed.** The table below (kept as written on 2026-11-18, rates corrected) assumed
every post carries an EMPTY LEZ block: 714-byte blocks in 891-byte transactions, the median of channel
0101 on the public Logos testnet over two days. It is the cost for a quiet chain. It never bounded the
cost for a busy one: per update the cost grows with the bytes posted since the last checkpoint, and LEZ's
own limit is 1 MiB a block (`DEFAULT_MAX_BLOCK_SIZE`, LEZ rc3 `lez/system_accounts/src/lib.rs:26`; our demo
chain's genesis sets the same, `public-demo/PLAN.md` (not published) line 136). The 99,627-byte blocks are about a tenth of it.

Segments: this section counts the executor's segments at po2 19, about **0.46M user cycles a segment**
(102.7M / 223), so +20 segments is about **9.2M user cycles over TrustedTip**. The estimate used v7's
0.39M a segment (`public-demo/prove/seq-sig-20261117/README.md`), which makes +20 about 7.8M.

**Measured rates** (build host, executor, `RUN-AFTER-3AM.txt` steps 1c and 2):
- One SIGNED post, 1,000 vs 30,000 inscribed bytes (aux kind 3, T = 1): 1,199,897 and 6,284,962 check
  cycles, **175 cycles a byte** (two Blake2b passes, for the MsgId and the transaction hash, plus one
  software SHA-256 of the LEZ block). The run file expected 90–180.
- The update above, mostly UNSIGNED posts: about **119 cycles a byte** once the three signatures and key
  checks (about 3.0M) are taken out (one Blake2b pass plus one SHA-256).
- So Blake2b is about **56 cycles a byte** (the guess was 55) and the stock `sha2` SHA-256 about **63**
  (the guess was 45).
- A real 8-post run at the channel's real threshold (LEZ 82909..82916, empty blocks): 4,105,138 check
  cycles (aux kind 3, `witness-real-run3-t3`).

| Update with EMPTY blocks (891-byte transactions, 714-byte blocks), T = 3 | Posts | Hashing (measured rates) | Ed25519 + keys | Total over TrustedTip | Segments (0.46M / 0.39M) |
|---|---|---|---|---|---|
| hourly, median run | ~36 | ~4.0M | 2.97M | **~6.9M** (estimate was ~5.9M) | ~+15 / ~+18 |
| hourly, p90 run (25 to the third key) | ~45 | ~4.9M | 2.97M | **~7.9M** (estimate was ~6.6M) | ~+17 / ~+20 |
| **MEASURED: LEZ 4486..4528, full blocks in the prefix** | 43 | ~94.8M | ~3.0M | **98.9M** (1.2M of it outside the check) | **~+215** |

With empty blocks the p90 run is at the line, not "close" below it. With full blocks it is about ten times over.

Not in the table (both also assumed empty blocks before; corrected with the measured rates):
- A **deep checkpoint** (dispute resolution, re-anchor) spans the whole L1 finality bound: about 380 posts
  at 18 h. With empty blocks about **43M cycles** (about 93 segments, not 30M and 77); with full blocks
  it is bounded only by the bytes posted in those 18 h (380 posts of 99,627 bytes would be about 4.5G
  cycles). Rare, but it is the price of each dispute.
- An update after the gate was stopped hashes the whole prefix since the checkpoint: about 20 posts per
  hour stopped, about **2.1M cycles an hour** with empty blocks (not 0.6M), about 237M an hour with
  99,627-byte blocks.

### 7.1 Where the cycles go, and what could bring a full-block update under +20

**Why every byte is hashed** (READ `lez-bridge/l1sig/src/lib.rs`, `read_post`, `lez_header`,
`check_endorsement`). For each post of the run:
1. **MsgId**: `Blake2b-256(channel || u32 len || inscription || parent || signer)`, the WHOLE inscribed LEZ
   block included. The next post names it as its parent, so it is the chain link continuity needs. L1
   defines it that way (READ node `f6d4267` `core/src/mantle/ops/channel/inscribe.rs:105-108`:
   `InscriptionOp::id` hashes `self.encode()`).
2. **LEZ block hash**: `SHA-256("/LEE/v0.3/Message/Block/" || 0^8 || borsh(block_id, prev, timestamp,
   transactions, reverted))`, recomputed for the fold (does this post extend the tip?). A flat hash over the
   whole body; LEZ has no transaction root (READ LEZ rc3 `lez/common/src/block.rs`,
   `HashableBlockData::compute_hash`).
3. For a COUNTED post only, the **transaction hash** `Blake2b-256("MANTLE_TXHASH_V1" || whole transaction)`,
   which the Ed25519 signature covers (READ node `core/src/mantle/ops/mod.rs:54,90`;
   `lez/sequencer/actors/bedrock/src/actor.rs` `sign_and_submit` signs `tx.hash()`).

So it is (1) and (2) on every post and (3) on the T counted ones. **There is no header to check instead.**
The signature covers a flat Blake2b over the whole transaction, the MsgId a flat Blake2b over the whole
inscription, and the LEZ hash a flat SHA-256 over the whole body. None of them is a Merkle root, so no
"header plus path" shortcut exists without a change in Logos's formats. TrustedTip is cheap on the same
bytes (3.74M for this batch) because `outbound_core` hashes with RISC Zero's SHA-256 accelerator
(`risc0_zkvm::sha::Impl`), while `l1sig_core` uses the stock `sha2` and has no accelerator for Blake2b.

**Options.** Cycles are over TrustedTip on THIS batch (98.9M measured) unless marked; "full blocks" means
the T counted posts and the run after N also carry ~100 KB blocks.

| # | Option | Trust change | Work | Cycles on this batch | Full-block update under +20? |
|---|---|---|---|---|---|
| A | RISC Zero's accelerated `sha2` 0.10.9 fork in both l1sig guests (the patch `methods/attest_guest` already uses) | **None**: the same function on the same bytes; new image ids | One patch line per guest, new locks | GUESS ~−50M (SHA-256 ~63 → ~2 a byte), so ~+107 segments; built on the build host 2026-11-19 (both locks name the fork; new image ids), executor runs queued, not yet measured | No: Blake2b alone is ~56 a byte |
| B | Reuse TrustedTip's block hashes for posts up to N (compare the inscription to the batch's block bytes) | None | Moderate: the guest keeps the batch's borsh bytes | after A, about −1 to −2 cycles a byte: under 2M | No; A makes it pointless |
| C | Hand-tuned software Blake2b for RV32 | None | Days, with test vectors | Already ~7.2k cycles per 128-byte compression; GUESS −10 to −30 % of the Blake2b share | No |
| D | A Blake2b precompile | None | **Not available**: risc0-zkvm-platform 2.2.3 syscalls are SHA, bigint, bigint2, Poseidon2 (+ Keccak); risc0-zkvm 3.1.0 has Blake2b only as the host-side recursion hash suite (`receipt.rs:33`, `Blake2bCpuHashSuite`), not a guest syscall. Needs RISC Zero | GUESS, if it cost about what SHA-256 does: ~+5M | Yes, if it existed |
| E | More frequent updates (a shorter prefix) | None | Updater schedule | Removes the prefix, not the run after N: a median of 16 posts to the third distinct key must still be walked. At 99,627 bytes that tail alone is ~190M | No |
| F | Split the run into link proofs proved in parallel and composed | None | Large: a new aux kind, composition in the update guest | The same total; only wall time drops | No (same cost) |
| G | A cap on prefix bytes | None in the proof; **liveness**: under continuity the prefix only grows, so once a busy period passes the cap, no update can ever be made | Small | Refuses instead of paying | No: it turns cost into a permanent stall |
| H | The submitter counts each key's SMALLEST post after N | None | Witness tool only | Small here (the counted posts are 1,222–1,539 bytes) | Only when every key has a small post |
| I | Prover-supplied Blake2b midstates: for each uncounted post's MsgId the guest hashes only the last one or two 128-byte blocks (parent and signer) from a state the witness supplies; the prefix's LEZ blocks are not read; a counted block's descent from N is checked on the LEZ blocks themselves (supplied, hashed with A's accelerator) | **Yes, two ways**: (1) the prefix's binding to the real L1 MsgId chain rests on the Blake2b compression function resisting free-start (pseudo-)preimages, not only on the full hash; (2) the guest no longer proves that the posts fold to N and to the counted blocks (that those blocks are in those posts and nothing an honest fold would apply first sits there); only N's post and the counted posts are read in full, and descent from N is checked on the LEZ chain. What is lost becomes the endorsers' word, which §1 already assumes, but it is a weaker proof | ~150 lines (a Blake2b compression with a settable state and counter), witness tool, Python reference, tests; the gate and the run hash unchanged | GUESS ~4M (~0.6M for 40 midstate posts, ~0.5M for the 3 counted posts, 3.0M signatures): **~+9 segments on this batch** | **No in the worst case**: a counted post still needs one full Blake2b over its transaction for its signature. Three counted 99,627-byte posts are ~17M, plus 3M signatures and ~3M for the LEZ chain to them: ≈ +50 segments; at LEZ's 1 MiB limit ≈ +400 |
| J | Drop or relax continuity (start the run at N's post) | **Yes**: reopens §4 (T colluders forge from a made-up parent, never contested) | Small | Removes the prefix; the tail remains | No, and unsafe |
| K | Logos: sign and link by hash commitments: the transaction hash over op ids or an inscription hash, the MsgId over `Blake2b(inscription)`, and a LEZ block hash over a header with a body root | None for the gate; a protocol change to L1 and LEZ | Upstream | GUESS: constant per post, about the empty-block figure, ~+15 to +18 | **Yes** |
| L | #1129 (an L1 ledger root or a LEZ state commitment): route (c) | A different trust model (L1 finality instead of a committee) | Upstream | Not comparable | n/a |

**Recommendation.**
- Apply A now. It removes the SHA-256 half of the per-byte cost without changing what is proved, and it
  helps the quiet-chain case too. It does not fix full blocks.
- No option that leaves trust unchanged brings a full-block update under +20. Below A, Blake2b alone costs
  about 56 cycles a byte. One 99,627-byte post's MsgId is about 5.6M; one such post plus three
  signatures is already about +20.
- I is the strongest lever we could build ourselves. It brings this batch to about +9. It changes trust,
  and it still fails when the counted posts are full. Whether to take it is the owner's decision, not
  mine.
- The only clean fixes are upstream: a Blake2b precompile (D, RISC Zero) or hash-commitment formats (K,
  Logos and LEZ).

**Plain conclusion:** on a chain whose blocks are full, the seq-sig (b1) gate as designed costs far more
than +20 segments per update (measured +215 on this batch; the 223-segment proof would take about
5.6 h at about 90 s a segment on the 16 GB Apple M4 desktop, as v5's first update ran: 195 segments in 17,549.1 s,
`proposal/EVIDENCE.md` row 157; an extrapolation, not run). No cheap fix
keeps trust as it is. On a quiet chain (empty blocks) it costs about +15 to +20, at the line.

## 8. The six falsifiers (study §9)

| # | Falsifier | Addressed here | Open |
|---|---|---|---|
| 1 | Honest keys post twice at one parent in normal operation | Ejection needs the update's own COUNTED post and a sibling by the same key; other forks only open a dispute. Real data: no double post in 211 finalized posts, which finalized data cannot show anyway | Yes: needs uncle-block bodies or a mempool watch |
| 2 | Honest sequencers sign descendants of blocks they did not execute | The walk mirrors the fold. Real data: no skipped post in 211 | Yes: a property of LEZ's code |
| 3 | Testnet 0.4 runs one key or one operator | Small committees refused or unusable. Real data: four keys all posting (who operates them is unknown) | Yes: a question for Logos |
| 4 | The signed format changes between eras | Both known formats; a proven era rotation for a new fork digest | Partly: a codec change still needs a new image |
| 5 | Cost above about +20 segments | **EXCEEDED on a batch with full blocks** (MEASURED 2026-11-19): +98.9M cycles, about +215 segments over TrustedTip, for 43 posts of LEZ 4486..4528 (786,511 block bytes; eight blocks of 58,687–99,627 bytes in the unsigned prefix hold 756,076 of them). The +15 to +17 estimate assumed empty 714-byte blocks; with the measured rates empty blocks give about +15 to +20 (at the line at p90). No trust-neutral fix gets full blocks under +20 (§7.1) | **Tripped** for full blocks, and (MEASURED 2026-12-21, §12) in steady state on ordinary blocks: one contest window of real posts (1,210) is about +255 segments. Open: how full LEZ blocks will be, whether Logos or RISC Zero changes the hashing (§7.1 D, K), and chained pending updates (§12) |
| 6 | Logos rejects committee trust at the gate | — | Yes: a question for Logos |

## 9. Untested assumptions (open)

- A ChannelConfig op is the first op of its transaction. If not, `parse_config` refuses every real one
  and the gate can never rotate. No real config op has been seen.
- The JSON shape of a ChannelMultiSigProof as a node serves it.
- The fork-digest format is checked only against the node's op fixtures and our own encoder
  (`RUN-AFTER-3AM.txt` step 4 runs the node's hash vectors).
- LEZ timestamps are in milliseconds (real blocks: 1,794,910,000,602 for LEZ 83003, i.e. 2026-11-17).

## 10. Waiting on Logos

- **#1130**: slashing on evidence of two signed inscriptions with one channel and parent.
- **#1129**: a LEZ state commitment or an L1 ledger root (route (c), real stake-backing, and the only real
  answer to section 4).
- **An anchored LEZ 0.4 testnet** with at least 3 accredited keys from independent operators. Our own
  public chain (`lez.nameswallet.app`) runs `standalone`: no L1 channel at all.
- A stable, documented signed format across eras.
- The intended minimum stake and unstake delay for mainnet.

## 11. Public Logos testnet, channel 0404…04, 2026-12-20

Real data from the public Logos testnet (LEZ v0.4.1, node 0.4.x), read 2026-12-20 (read-only),
committed under `lez-bridge/l1sig/testdata/`:

- **Channel state** (`node-answers-0404/channel.json`): channel `0404…04`, **5 accredited keys**,
  `configuration_threshold = 4`, `transfer_threshold = 4`, `posting_timeframe = 900`,
  `posting_timeout = 150`, `config_tip_hash = 64941f56…662d`. Passes `Committee::check` and
  `L1SigGate`'s strict-majority rule (`2 * 4 > 5`).
- **Fork digest / era** (`node-answers-0404/chain-fork.json`, `GET /chain/fork`):
  `c0ec1cf209079fa3a82ef0c86c0525c75594e14e7910328b8f9f78fb32996bbf` (`Era::Forked`). Every node 0.4.x
  transaction starts with this 32-byte digest; with it, every transaction hash recomputes verbatim.
- **278 real posts** (`testnet-0404-posts.json`, LEZ blocks 24086–24363; raw L1 slot window in
  `node-answers-0404/blocks-slot_from=6225943&slot_to=6230942.json`): every post parses in
  `Era::Forked(c0ec…)`, matches the node's Blake2b transaction hash, verifies strictly (Ed25519) against
  the accredited key it names, and its LEZ v0.4.1 block hash recomputes (`tests/real_posts_0404.rs`,
  plus offline `l1sig-fetch.py collect` check in `tools/test_l1sig_fetch.py`). Four of the five keys
  posted; key index 1 (`431e4ff1…fd3b`) posted none in this window.
- **Real 4-of-5 checkpoint witness & Option A measurement** (`witness-real-0404-t4.json`, anchor LEZ
  24283, 15 posts LEZ 24283–24297, 37,089-byte borsh aux input, 4 distinct signatures at LEZ 24283,
  24284, 24292, 24297, signer bitmap `0b11101`):
  - Native check (`l1sig_core`): passes at T = 4; refused at T = 4 if any one of the 4 signatures is
    dropped or if a wrong era is supplied.
  - Executor measurement (`l1sig_aux_guest` with Option A's RISC Zero accelerated `sha2` 0.10.9 patch,
    LEZ v0.4.1, executor only, no proof, no chain): **6,699,324 user cycles** (7,372,800 total cycles,
    **8 segments** at default po2 20), of which the endorsement check itself took **6,623,772 cycles**.
    Native guest image IDs (2026-12-21, after the V2 update journal and the reclaim pass-through):
    `UPDATE_IMAGE_ID=0xe0f975f2d8e17077ddb441e1e95a421b044bc154b1b1fb1b4bf72863cca1e97a`,
    `AUX_IMAGE_ID=0x80f7de37b84839573540dd819771592824d97759ec00a1c7ab4403cac31eacfe`; re-measured on the same
    witness with these ids: the same 6,699,324 user cycles, 8 segments. The first measurement's ids
    (`0x025b4613…d711` / `0xb2303782…40cd`) are obsolete, and `L1SigDeploy.s.sol` refuses the old update id.
    These are native builds from one checkout folder, not the reproducible build. A native guest build
    embeds its source paths, so the same commit built in another folder gives other ids: the integrated
    copy (same guest sources, git trees equal) printed `UPDATE_IMAGE_ID=0x91a6832a…27e8` and
    `AUX_IMAGE_ID=0x45b386b2…ac42`. So no id above is a deploy value: a deploy pins the ids `l1sig ids`
    prints for the reproducible (Docker) build it ships, and the old-id refusal only catches that one
    earlier build.
  - **Against §7's falsifier-5 ceiling** (+20 segments over TrustedTip: ~9.2M user cycles at po2 19 /
    0.46M per segment, or ~7.8M at v7's 0.39M per segment): **6.70M user cycles** sits **under the
    line** (~14.6 segments at 0.46M/seg, ~17.2 segments at 0.39M/seg, 8 segments at default po2 20).
    This witness has no unsigned prefix (it starts at the anchor post); an update with a long unsigned
    prefix or full blocks still pays software Blake2b (~56 cyc/B) and exceeds +20 segments as §7.1
    concludes.
- **Liveness under a 4-of-5 committee with one silent key:** because `threshold = 4` of 5 and key
  `431e4ff1…` is silent, the committee currently operates with **zero fault tolerance** — all 4 live
  keys must post and sign every update, rotation, and deep checkpoint. **One more silent, offline, or
  ejected key drops the active signers to 3 < 4 and stalls the gate** (even rotating the committee out
  of that state requires 4 signatures on a `ChannelConfig` op).

## 12. Run length in steady state, public testnet, 2026-12-21 (MEASURED; a known limit)

**Why runs are long.** The gate holds one pending update at a time (`PendingExists`), and the checkpoint moves
only at `finalize`, one `CONTEST_WINDOW` after `submit`. Every run starts at the checkpoint. So a gate that keeps
up with LEZ submits, at every update, at least one contest window of posts, plus the L1 finality lag of its
anchor. v8 declares `CONTEST_WINDOW` 86,400 s and the LIB trails the tip by 7.8–8.3 h.

**The channel** (`deploy/l1sig-fetch-041.py collect`, 19 windows of 5,000 final slots, read-only from a Logos
Blockchain node): 1,301 posts, LEZ 23703–25003, 26.4 h, 0 gaps, MsgId chain unbroken (1,300/1,300). 49.3
posts an hour. Inscribed LEZ blocks: mean 2,904 bytes, p90 3,921, max 421,281; 3.78 MB in all.

**The aux guest's endorsement check on real runs** (`l1sig aux`, aux kind 3, executor only, no proof, cold
reproducible build `l1sig_aux_guest` 0xd60fd5f9…2911, mbp):

| Run (first post → anchor; signed posts) | Posts | User cycles | Segments (po2 20) |
|---|---|---|---|
| anchor 24184 (the run starts there); signed 24311, 24325, 24340, 24355 | 172 | 21.6M | 23 |
| 24500 → anchor 24920 (~9 h: the first update after genesis); signed 24921, 24934, 24948, 24959 | 460 | 167.2M | 176 |
| 23750 → anchor 24920 (~24 h: one contest window, steady state); signed as above | 1,210 | 242.9M | 255 |

Both long runs cross LEZ 24746, whose post is `[0x11 inscribe, 0x14 ChannelTransfer, 0x00 Transfer]` (the
1,210-post run also 23819): the native check and the guest accept them (see `deploy/l1sig-fetch-041.py`).
Cycles follow bytes, not posts: the 460-post run holds the 421,281-byte block.

Program deploys are the big bytes. Measured the same way on SYNTHETIC posts of a local 0.4.1 chain's real blocks
(the mbp's soak chain, LEZ 1030..1179, `l1sig-fetch.py synth`, 4 rotating keys, threshold 3): 75 blocks holding the
light client's deploys (`attest_guest_public` 1,102,012 and the probe 469,104 bytes, in 16 segments of up to
100 KB; 1,574,698 block bytes) 99.97M user cycles, 105 segments; the next 75 ordinary blocks (173,828 bytes) 15.73M,
17 segments. About 60 cycles per deploy byte in the aux guest: v8's four deploys (2,613,692 bytes) add at least
157M cycles to the first update (the update guest walks the same posts and does more), the token and bridge alone
(1,042,576) at least 63M. Hence RUNBOOK §6.3's two sittings. The update guest against the aux guest on the same posts: the deploy
rehearsal's update 1 (r10, 2026-12-21: LEZ 170..265 of a local chain, holding its token and bridge deploys; 98
synthetic posts, 1,087,947 bytes) took 74.85M user cycles (81 segments) in `outbound_guest_l1sig` and 68.80M (72
segments) in `l1sig_aux_guest` given the same witness as a checkpoint: about 1.09x (46 cycles per deploy byte there).
So a steady-state day of the update guest is about 265M cycles (~280 segments), and the first update with all four
deploys about 1.1-1.4x that.

**Not measured:** the update guest (`outbound_guest_l1sig`) on real blocks (on a local chain's it costs about
1.09x the aux guest, above). It refuses a chain without the bridge program ("the bridge is not initialised by the end of the batch"), and the public testnet has none until
v8's programs phase. It walks the same posts, so expect at least the aux figures. Measure it on the first real
update after v8's genesis.

**Against falsifier 5** (+20 segments over TrustedTip, §8): a steady-state update is about +255 segments of
post-walking alone, more than ten times the line, on ordinary (mostly empty) blocks. Proving it is meant for a GPU,
and it fits one easily. **Measured 2026-12-21:** the 1,210-post run above (`l1sig_aux_guest`, the reproducible
build, 242.9M user cycles, 255 segments), proved on a Colab L4 by `lez-bridge/outbound-l1sig/colab-prove.sh aux`:
the succinct proof 870.9 s (about 3.4 s a segment; one sample of GPU memory read 10.4 GB), the Groth16 wrap 123.6 s on the CPU
(7.7 GB); its journal is byte-equal to the mbp executor's, and the seal passed a read-only `verify` on Sepolia's
verifier 3.1.0 (`0x8c915b50…aB3b`; one bit of the digest changed: `VerificationFailed`). The aux guest is a floor
for the update guest (about 1.09x, above): a steady-state daily update is about 16 min of GPU and 2 min of CPU. The
first one, with every deploy, is estimated from the deploy-byte floors above at roughly 20-25 min (not measured). A fresh runtime first spends about 70 min on setup and the CUDA
build; the whole session took 4.7 compute units. The Ethereum side is not the limit either: with the linear `runHashOf`
(2026-12-21), `submit` of 1,500 posts costs 3.08M transaction gas and 97,412 calldata bytes, a contest naming
its last post 2.75M (`test_SubmitAndContestALongRun`). Before that fix `runHashOf` cost 31M gas at 350 posts and
ran out of gas at 1,500: no steady-state submit or contest could have been sent.

**What would shorten runs** (design, not built): let a submit chain off the pending update (its run starting at
the pending anchor; finalize in order; a contest on one drops it and every later one), so a run is the posts
between two submits, not a contest window; or a shorter `CONTEST_WINDOW` (its floor is the L1 finality bound
plus the 6 h watcher margin, so about 14–15 h at today's LIB lag).
