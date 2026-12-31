#!/usr/bin/env node
// SPDX-License-Identifier: MIT OR Apache-2.0
// TEST ONLY. Stands in for `release-prover.sh` (call format 1, docs/PLAN-PAYOUT-SERVICE.md): the same arguments, the exit
// secret on stdin, `journal.hex` and then `receipt.bin` in --out. It checks what the real guest checks (the exit is in the
// tree the leaves give) and proves nothing: only this folder's `backend.mjs` takes its "receipt".
//   HELPER_FAIL_ONCE=<file>: the first call fails like a computer short of memory (exit 75), the second as if killed (137).
import { readFileSync, writeFileSync, existsSync } from "node:fs";
import * as c from "./codec.mjs";
const argv = process.argv.slice(2);
const at = (k) => { const i = argv.indexOf("--" + k); if (i < 0) die(2, "missing --" + k); return argv[i + 1]; };
function die(code, why) { console.log("Error: " + why); process.exit(code); }
if (argv[0] === "check" || argv[0] === "check-reclaim") {
  const v = at("verifier"), ok = v === "3.2.0"; // as the real one: the same release program behind an older verifier refuses these proofs
  console.log(JSON.stringify({ format: 1, ok, image: at("image-id"), bridge: "fake", verifier: "3.2.0", reason: ok ? null : "this proof helper makes proofs for verifier 3.2.0; this bridge has another one" })); process.exit(0);
}
if (!["release", "reclaim"].includes(argv[0]) || at("secret-file") !== "/dev/stdin" || !argv.includes("--prove")) die(2, "unknown call");
const once = process.env.HELPER_FAIL_ONCE; if (once && !existsSync(once)) { writeFileSync(once, "1"); die(75, "only 18% of memory is free (25% is needed): close a large app and try again"); }
if (once && readFileSync(once, "utf8") === "1") { writeFileSync(once, "2"); process.exit(137); }
const k = c.unhex(readFileSync(0, "utf8").trim()); if (k.length !== 32) die(2, "the secret is not 32 bytes");
const leavesOf = () => readFileSync(at("leaves"), "utf8").trim().split("\n").map(c.unhex);
if (argv[0] === "reclaim") { // the deposit is in the tree, and the final state is the one the vault fixed
  if (c.hex(c.sha256(readFileSync(at("state")))) !== at("final-state")) die(2, "this file is not the bridge's final state");
  const ck = c.sha256("RFP022/ck", k), tk = c.unhex(at("token")), dn = c.word(BigInt(at("denom")));
  const cfgId = c.sha256(c.keccak("RFP022/cfg/v1"), c.word(BigInt(at("chain-id"))), c.unhex(at("vault")), c.unhex(at("lez-chain-id")), c.unhex(at("zone-id")), c.unhex(at("program-id"))); // as the real one: from its five parts
  const cm = c.sha256("RFP022/dep", ck, c.unhex(at("dest")), tk, dn, cfgId), all = leavesOf();
  if (!all.some((l) => l.equals(c.sha256(c.keccak("RFP022/deposit-leaf/v1"), cfgId, tk, dn, cm)))) die(4, "this secret, account and amount belong to no deposit of this bridge");
  const j = c.words(cfgId, c.rootOf(all), c.unhex(at("final-state")), c.sha256("RFP022/nfrc", k), tk, dn, c.unhex(at("recipient")), c.unhex(at("relayer")), c.word(BigInt(at("relay-fee"))));
  await new Promise((r) => setTimeout(r, 2500));
  writeFileSync(at("out") + "/journal.hex", c.hex(j) + "\n"); writeFileSync(at("out") + "/journal.sha256", c.hex(c.sha256(j)) + "\n");
  writeFileSync(at("out") + "/receipt.bin", ("TEST ONLY receipt " + c.hex(c.sha256(j))).padEnd(2000, ".")); process.exit(0);
}
const cfg = c.unhex(at("cfg-id")), dest = c.unhex(at("eth-dest")), token = c.unhex(at("token")), denom = c.word(BigInt(at("denom")));
const E = c.sha256(Buffer.from("RFP022/exit"), k, dest, token, denom, c.word(BigInt(at("max-relay-fee"))), cfg);
const leaves = readFileSync(at("leaves"), "utf8").trim().split("\n").map(c.unhex);
const leaf = c.sha256(c.keccak("RFP022/exit-leaf/v1"), cfg, token, denom, E);
if (!leaves[Number(at("index"))]?.equals(leaf)) die(2, "this exit is not in the tree at that place");
const j = c.words(cfg, c.rootOf(leaves), c.sha256(Buffer.from("RFP022/nfr"), k), token, denom, dest, c.unhex(at("relayer")), c.word(BigInt(at("relay-fee"))));
await new Promise((r) => setTimeout(r, 2500));
writeFileSync(at("out") + "/journal.hex", c.hex(j) + "\n"); writeFileSync(at("out") + "/journal.sha256", c.hex(c.sha256(j)) + "\n");
writeFileSync(at("out") + "/receipt.bin", ("TEST ONLY receipt " + c.hex(c.sha256(j))).padEnd(2000, "."));
