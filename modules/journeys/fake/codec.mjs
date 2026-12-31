// SPDX-License-Identifier: MIT OR Apache-2.0
// Hashes, account ids, RLP and ABI words for the fake chains (backend.mjs). TEST ONLY.
import { createHash } from "node:crypto";

export const sha256 = (...parts) => { const h = createHash("sha256"); for (const p of parts) h.update(typeof p === "string" ? Buffer.from(p) : p); return h.digest(); };
export const hex = (b) => "0x" + Buffer.from(b).toString("hex");
export const unhex = (s) => Buffer.from(String(s).replace(/^0x/, ""), "hex");

// keccak-256 (FIPS-202 permutation with the original 0x01 padding).
const RC = []; const ROT = [];
{
  let r = 1;
  for (let i = 0; i < 24; i++) {
    let c = 0n;
    for (let j = 0; j < 7; j++) { r = ((r << 1) ^ ((r >> 7) * 0x71)) % 256; if (r & 2) c ^= 1n << ((1n << BigInt(j)) - 1n); }
    RC.push(c);
  }
  let x = 1, y = 0;
  for (let t = 0; t < 24; t++) { ROT.push([x, y, ((t + 1) * (t + 2) / 2) % 64]); [x, y] = [y, (2 * x + 3 * y) % 5]; }
}
const M = (1n << 64n) - 1n;
const rol = (v, n) => n === 0 ? v : (((v << BigInt(n)) | (v >> BigInt(64 - n))) & M);
export function keccak(input) {
  const msg = typeof input === "string" ? Buffer.from(input) : Buffer.from(input);
  const rate = 136; const pad = Buffer.alloc(rate - (msg.length % rate)); pad[0] = 1; pad[pad.length - 1] |= 0x80;
  const data = Buffer.concat([msg, pad]); const s = new Array(25).fill(0n);
  for (let off = 0; off < data.length; off += rate) {
    for (let i = 0; i < rate / 8; i++) s[i] ^= data.readBigUInt64LE(off + i * 8);
    for (let round = 0; round < 24; round++) {
      const c = []; for (let x = 0; x < 5; x++) c[x] = s[x] ^ s[x + 5] ^ s[x + 10] ^ s[x + 15] ^ s[x + 20];
      for (let x = 0; x < 5; x++) { const d = c[(x + 4) % 5] ^ rol(c[(x + 1) % 5], 1); for (let y = 0; y < 25; y += 5) s[x + y] ^= d; }
      let cur = s[1];
      { let x = 1, y = 0; for (const [, , n] of ROT) { [x, y] = [y, (2 * x + 3 * y) % 5]; const t = s[x + 5 * y]; s[x + 5 * y] = rol(cur, n); cur = t; } }
      for (let y = 0; y < 25; y += 5) { const t = s.slice(y, y + 5); for (let x = 0; x < 5; x++) s[x + y] = t[x] ^ (~t[(x + 1) % 5] & M & t[(x + 2) % 5]); }
      s[0] ^= RC[round];
    }
  }
  const out = Buffer.alloc(32); for (let i = 0; i < 4; i++) out.writeBigUInt64LE(s[i], i * 8); return out;
}
export const selector = (sig) => keccak(sig).subarray(0, 4).toString("hex");

const B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
export function b58(bytes) { let n = BigInt(hex(bytes)); let s = ""; while (n > 0n) { s = B58[Number(n % 58n)] + s; n /= 58n; } for (const b of bytes) { if (b) break; s = "1" + s; } return s; }
export function unb58(s) { let n = 0n; for (const c of s) { const i = B58.indexOf(c); if (i < 0) throw new Error("not base58: " + s); n = n * 58n + BigInt(i); } return unhex(n.toString(16).padStart(64, "0")); }

// LEZ ids
const PDA_PREFIX = Buffer.from("/LEE/v0.2/AccountId/PDA/\0\0\0\0\0\0\0\0");
export const CONFIG_SEED = Buffer.from("/RFP022/bridge/config/v1/000000/");
export const pda = (program, seed) => sha256(PDA_PREFIX, program, seed);
export const systemProgram = (name) => { const p = Buffer.alloc(32); p.write(name); return pda(Buffer.alloc(32, 0xfd), sha256(Buffer.from("/LEE/SystemUpgrader/v1/Name\0\0\0\0\0"), p)); };
export const u8 = (n) => Buffer.from([n]);
export const u32le = (n) => { const b = Buffer.alloc(4); b.writeUInt32LE(n); return b; };
export const u64le = (n) => { const b = Buffer.alloc(8); b.writeBigUInt64LE(BigInt(n)); return b; };
export const u128le = (n) => { const b = Buffer.alloc(16); b.writeBigUInt64LE(BigInt(n) & M, 0); b.writeBigUInt64LE(BigInt(n) >> 64n, 8); return b; };

// ABI
export const word = (v) => typeof v === "string" ? unhex(v.replace(/^0x/, "").padStart(64, "0")) : Buffer.isBuffer(v) ? Buffer.concat([Buffer.alloc(32 - v.length), v]) : unhex(BigInt(v).toString(16).padStart(64, "0"));
export const words = (...vs) => Buffer.concat(vs.map(word));

// Trees (the vault's deposit and exit trees: SHA-256, depth 32)
export const ZEROS = [Buffer.alloc(32)]; for (let i = 0; i < 32; i++) ZEROS.push(sha256(ZEROS[i], ZEROS[i]));
export function rootOf(leaves) { let layer = leaves; for (let h = 0; h < 32; h++) { const next = []; for (let i = 0; i < Math.max(layer.length, 1); i += 2) next.push(sha256(layer[i] ?? ZEROS[h], layer[i + 1] ?? ZEROS[h])); layer = next; } return layer[0]; }

// RLP, one-leaf account and storage tries, block headers
const rlpLen = (n, base) => { if (n < 56) return Buffer.from([base + n]); const b = unhex((n.toString(16).length % 2 ? "0" : "") + n.toString(16)); return Buffer.concat([Buffer.from([base + 55 + b.length]), b]); };
export const rlp = (b) => b.length === 1 && b[0] < 0x80 ? Buffer.from(b) : Buffer.concat([rlpLen(b.length, 0x80), b]);
export const rlpList = (items) => { const p = Buffer.concat(items); return Buffer.concat([rlpLen(p.length, 0xc0), p]); };
const minimal = (n) => { const s = BigInt(n).toString(16); return BigInt(n) === 0n ? Buffer.alloc(0) : unhex(s.length % 2 ? "0" + s : s); };
const leafPath = (key) => Buffer.concat([Buffer.from([0x20]), key]);
export function oneSlotProof(vault, slot, value) {
  const storageLeaf = rlpList([rlp(leafPath(keccak(slot))), rlp(rlp(minimal(value)))]);
  const storageRoot = keccak(storageLeaf); const codeHash = Buffer.alloc(32, 0x99);
  const account = rlpList([rlp(minimal(1)), rlp(Buffer.alloc(0)), rlp(storageRoot), rlp(codeHash)]);
  const accountLeaf = rlpList([rlp(leafPath(keccak(vault))), rlp(account)]);
  return { stateRoot: keccak(accountLeaf), proof: { address: hex(vault), nonce: "0x1", balance: "0x0", storageHash: hex(storageRoot), codeHash: hex(codeHash), accountProof: [hex(accountLeaf)], storageProof: [{ key: hex(slot), value: "0x" + BigInt(value).toString(16), proof: [hex(storageLeaf)] }] } };
}
export function headerWithHash(number, timestamp, stateRoot) {
  const rep = (b, n = 32) => hex(Buffer.alloc(n, b));
  const h = { parentHash: rep(0x11), sha3Uncles: "0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347", miner: "0x8f614cdb61e37b6f18d9705942c93fa86b04d711", stateRoot: hex(stateRoot),
    transactionsRoot: rep(0x33), receiptsRoot: rep(0x44), logsBloom: rep(0, 256), difficulty: "0x0", number: "0x" + number.toString(16), gasLimit: "0x1c9c380", gasUsed: "0x5208", timestamp: "0x" + timestamp.toString(16),
    extraData: "0x66616b65", mixHash: rep(0x55), nonce: "0x0000000000000000", baseFeePerGas: "0x27", withdrawalsRoot: rep(0x66), blobGasUsed: "0x0", excessBlobGas: "0x0", parentBeaconBlockRoot: rep(0x77),
    requestsHash: "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855" };
  const ints = new Set(["difficulty", "number", "gasLimit", "gasUsed", "timestamp", "baseFeePerGas", "blobGasUsed", "excessBlobGas"]);
  h.hash = hex(keccak(rlpList(Object.entries(h).map(([k, v]) => rlp(ints.has(k) ? minimal(v) : unhex(v))))));
  return h;
}
