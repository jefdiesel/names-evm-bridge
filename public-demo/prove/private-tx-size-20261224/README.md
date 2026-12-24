# Private transaction and proof sizes on the public Logos testnet (2026-12-24)

<!-- SPDX-License-Identifier: MIT OR Apache-2.0 -->

RFP-021 P2 asks for the proof size per action. On LEZ every private transaction carries one proof whatever it does
(a light-client update, an attested claim or a transfer), so the proof size per private action is that proof's size.
Measured from the blocks of the public Logos testnet (LEZ v0.4.1) (`https://testnet.lez.logos.co`), reads only.

**Result.**
- **Proof:** 285 private transactions in 279 blocks (3807 to 28252, of 28,405 blocks) carry a proof of exactly
  **223,047 bytes**, each with a 222,668-byte seal. That is LEZ v0.4.1's own constant `PROOF_BYTES = 223_047`
  (`lez/programs/fee/core/src/market.rs`, "a succinct receipt with its claim pruned to a digest, whatever the
  transaction proves"), the size each private transaction's proof is charged at.
- **Whole transaction:** in a sample of 22 of those blocks, a private transaction is 235,661 to 238,627 bytes. The
  proof is 223,047 of them (about 94 %); the rest (public context, execution, nonces, fee, evidence, witnesses) is
  12,609 to 15,575 bytes.
- 276 of the 279 blocks were finalized when read, and 3 were pending.

**How a proof is found** (`private-tx-size.py`). Each block is read with `getBlockRange [b, b]` and decoded as borsh
`common::block::Block`, whose layout is `lez-bridge/outbound/core/src/wire.rs`. A private transaction is tag 1, and its
proof field is `borsh(risc0 InnerReceipt)`. A proof counts only if all of these hold:
- a 4-byte length comes first;
- the variant byte after it is 1 (Succinct);
- the seal's word count fits inside the proof;
- the hash function string `poseidon2` follows the seal.

In block 3807, fully checked by hand, the proof is followed by a public transaction (tag 0), one receipt and the
finalized status byte, which together end the block exactly.

**Files.**
- `block-sizes.py` → `block-sizes.out`: every block over 20,000 bytes. Four 50-block ranges failed there and were
  read one block at a time by the next script.
- `private-tx-size.py` → `proofs.out`: every block of at least 223,100 bytes, plus the four failed ranges.
- `txsize.py` → `tx-sizes.out`: the 22-block sample. Each script is stdlib only; run it with `python3 -I`.
