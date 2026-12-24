# RFP-021 light client on the public Logos testnet (LEZ v0.4.1), 2026-12-24

The RFP-021 light client deployed on the public Logos testnet (`https://testnet.lez.logos.co`, LEZ v0.4.1,
channel `0x0404…0404`, zone `0x52a0e231…1bcb`), started at a Sepolia finalized checkpoint, advanced by a public
committee update and a public finality update, and used by its reference consumer. Every row is re-read by
`scripts/verify-evidence.sh` (row `lc-041` of `docs/evidence-checks.json`).

## What is deployed

| | Id |
|---|---|
| `eth_attest` (immutable; `attest_guest_public`, the build with the public update path) | program `HmzVnCcry6iRVsZKV6EJJJ8GKTmErmSg9d4WgPgvKFS4`, image `0x7d82678b3bb43c80263d202fea13e77fff7ae52e107e7322f1abb105465db38b` (the reproducible id: `docs/REPRODUCIBLE-BUILDS.md`) |
| Reference consumer (probe), immutable | program `9n1Sa559gdR7AhjTGXc1SqNtsSBp28UyiRfZ33Tj9b7x`, image `0x1273a51bfeff0dbbb526b59d2e03096ca317ba455839f66527f9113a3f61bf92` |
| Instance | `0xf55aff0b2e22008dced7f4b1953fe6fd124f39a63d25005556292f929fc32b25`; its store `D5K6KC8BtHtg1CdHLqVN6EE6pgRc4tDZAEtwroDz5rJe` (derived from program and instance) |

## Transactions

| Step | LEZ block | Transaction |
|---|---|---|
| Deploy `eth_attest`: 11 segments and the header, 12 transactions | 28613–28631 | first `b2e637dd9ba89b4146ff1ffab5c1fa0cf069209071bd06e892640746e78ea45e`, last `dbfb141f61942c4c8a02df08b637ddec47efb2d92fcca84642ed78cbc85cde2c` |
| `Init` at Sepolia's finalized checkpoint (slot 11,864,832, period 1448, checkpoint `0x187446ca…9818`); the bootstrap was verified natively first | 28651 | `f26c34bc6b30afb78a107afc4833883a37d1edf5699a4145815f684fe92291e1` |
| Committee update for period 1448, public, 480 of 512 signers: Begin | 28653 | `a179ab69738e98b29d1591a63926155a763caff67858a8b7927af2c0bb55220c` |
| Same, Finish: the store learns its next committee | 28654 | `04b225dff8ba7841a1977e4669d3e747d5c36dff27ef421fb737f7d9f8e5017a` |
| Finality update, public: slot 11,864,832 → 11,864,864 | 28657 | `84b3d93b364233b63249c1d6fc5ab7f84a36a67fb3d352287fb8f562584b03e9` (receipt: success, fee 76,978,000) |
| Consumer statement under that update's anchor, public | 28683 | `849fb5db4a68b5029a1684aca66a25867c51f02978e2874fd89751d7a5ac94ef` (fee 2,193,872; 6,097 wire bytes) |

**The statement.** A storage-slot statement through the probe: the v5 vault `0xAFbDF192434E9888Bb23DAE6f2D15Eea6246eD10`
on Sepolia, mapping `isDepositRoot` (storage slot 83) at key
`0x64dcf21bd6c5b15649de1a040f0657f7f63bda7ed02e5109d1cf0d1f06677d07`, value 1. The proof is `eth_getProof` at the
anchor the finality update recorded (execution block hash `0x3d994ccbbd421e7027b09537bd7e9f40a8cbf3d28876b9bff613445da2231454`,
9 account nodes), checked natively before sending. Statement id
`0x0101cacf21ba4a9da9b9c8a106101d58947d84584442b50cbe7e3faf3622ad3a`, held by the probe's actor account of the
sender afterwards. Public Sepolia nodes serve `eth_getProof` only for about the last 128 blocks; at the time of the
statement tenderly, publicnode and drpc refused this block and thirdweb served it.

## After these

An update loop sends a finality update every 4 hours and each period update as it comes, in public transactions.
The store's head moves forward; `scripts/verify-evidence.sh` checks it is at or past the slot recorded here.

## Check it yourself

```sh
scripts/verify-evidence.sh                            # every row, row lc-041 against https://testnet.lez.logos.co
scripts/verify-evidence.sh --offline docs/evidence-answers   # the saved answers, no network
```
