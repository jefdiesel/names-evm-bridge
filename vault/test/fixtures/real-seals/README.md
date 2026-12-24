# Real Groth16 seals (test fixtures)

<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

Read by `vault/test/L1SigRealSeal.t.sol` (`L1SIG_SEAL_DIR=test/fixtures/real-seals/<name>`, with a Sepolia fork).
Each folder: `seal.hex` (selector `0xe71e6620` + the 256-byte proof, as RISC Zero's verifier 3.1.0 takes it),
`journal.hex`, `image-id.txt`.

Made 2026-12-21 on Colab runtimes. The Groth16 step ran on the CPU with RISC Zero's prover image
`risczero/risc0-groth16-prover:v2026-10-20.1` (index `sha256:e8c2068f…5e47`, run through `scripts/repro-chroot`). The
update and aux seals: `lez-bridge/outbound-l1sig/colab-prove.sh` on an L4 runtime (succinct proof on the GPU). The
release and reclaim seals: on a CPU runtime, `outbound_host release … --prove` and `reclaim_host vector --prove-out`
(the prove gate: `RISC0_PROVER=local`), then `outbound_wrap`. The guest ELFs are the reproducible build's
(`scripts/repro-chroot`, source of `5e2e734`), given to the hosts with `--elf`/`--image-id`. These four images are
the ones deployment `v8` pins (`VERSIONS.toml`):

| Folder | Image | Input |
|---|---|---|
| `l1sig-aux0404` | `l1sig_aux_guest` `0xd60fd5f9…2911` | REAL posts of the public Logos testnet's channel `0404…04` (`lez-bridge/l1sig/testdata/witness-real-0404-t4.json`) |
| `l1sig-u2` | `outbound_guest_l1sig` `0x41fbb5bd…f9ab` | the deploy rehearsal's SYNTHETIC 3-of-4 committee, blocks 265..274 (its journal is byte-equal to the one the native ELF gave) |
| `release` | `release_guest` `0x98728e5b…32f9` | `vault/test/fixtures/release_vector.json` `releases[0]` (batch 0, leaf 3; 36,434 cycles); its journal = the vector's |
| `reclaim` | `reclaim_guest` `0x5ef74cc7…937c` | `reclaim_host`'s fixture, deposit 0 (96,979 cycles); its journal = `lez-bridge/reclaim/fixtures/reclaim_vector.json` `reclaims[0]` |

All four passed a read-only `verify()` on Sepolia's `RiscZeroGroth16Verifier` 3.1.0 (`0x8c915b50…aB3b`) on 2026-12-21,
and reverted `VerificationFailed` (`0x439cc0cd`) with one bit of the journal digest changed or another image id; on a
Sepolia fork `L1SigRealSeal.t.sol` passes 3/3 for each (12/12). Test proofs of public data: not a deploy, and
nothing was submitted anywhere.
