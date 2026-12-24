# Public Logos testnet (LEZ v0.4.1) blocks 24184-24383 (channel 0404…04)

`block-<id>.bin`: each block's borsh bytes exactly as `getBlockRange` returned them from
https://testnet.lez.logos.co on 2026-12-20 (two read-only calls, `[24184, 24283]` and `[24284, 24383]`,
base64-decoded, nothing else changed). Every one of these blocks that has a Logos Blockchain post in
`../testnet-0404-posts.json` (LEZ 24184-24363, 180 blocks) recomputes the same block hash as its
inscribed copy. Used to measure the accredited-route update guest on real blocks ending at the witness
anchor 24283 (`../witness-real-0404-t4.json`).
