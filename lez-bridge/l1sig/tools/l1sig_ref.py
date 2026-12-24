# SPDX-License-Identifier: MIT OR Apache-2.0
"""Stdlib reference for the accredited-checkpoint route (branch seqsig-accredited).

An implementation of the Logos Blockchain channel formats written independently of the Rust crate
`l1sig_core` (lez-bridge/l1sig/src/lib.rs), so the two can check each other on the same vectors.
Python 3 standard library only; run scripts that import it with `python3 -I`.

Formats (sources: logos-blockchain tag 0.3.4 and 0.3.5-rc.1 = f6d4267f, the rev LEZ v0.4.0-rc3 pins):
- transaction hash: Blake2b-256(b"MANTLE_TXHASH_V1" || encoding); encoding = [fork digest (32 bytes,
  from 0.3.5) ||] op count (u8) || (opcode || op payload)...  (core/src/mantle/transactions/tx_list/op_refs.rs,
  0.3.4 core/src/mantle/ops/mod.rs)
- ChannelInscribe (0x11) payload: channel[32] || u32le(len) || inscription || parent[32] || signer[32];
  its MsgId = Blake2b-256(payload)  (core/src/mantle/ops/channel/inscribe.rs `id`)
- ChannelConfig (0x10) payload: channel[32] || parent[32] || u16le(n) || keys[32]*n || u32le(timeframe)
  || u32le(timeout) || u16le(configuration_threshold) || u16le(transfer_threshold); its id (the
  channel's config tip) = Blake2b-256(payload)  (core/src/mantle/ops/channel/config.rs)
- Transfer (0x00) payload: u8(n_in) || inputs[32]*n_in || u8(n_out) || (u64le value || pk[32])*n_out
- the inscribed LEZ block: borsh Block {header {block_id u64, prev_block_hash, hash, timestamp u64}, body,
  bedrock_status u8}; hash = SHA-256("/LEE/v0.3/Message/Block/" || 0^8 || bytes[0:40] || bytes[72:-1])
  (LEZ v0.4.0-rc3 lez/common/src/block.rs:131-140)
"""
import hashlib
import struct

TXHASH_TAG = b"MANTLE_TXHASH_V1"
OP_TRANSFER, OP_CONFIG, OP_INSCRIBE = 0x00, 0x10, 0x11
LEZ_BLOCK_PREFIX = b"/LEE/v0.3/Message/Block/" + b"\x00" * 8
COMMITTEE_TAG = b"RFP022/l1sig/committee/v1"
RUN_TAG = b"RFP022/l1sig/run/v1"

# ---- Ed25519 (RFC 8032 section 6 reference; verify with the strict rules of verify_strict: canonical
#      S < L, canonical A and R encodings, neither of small order) ----
p = 2**255 - 19
L = 2**252 + 27742317777372353535851937790883648493
d = -121665 * pow(121666, p - 2, p) % p


def _inv(x):
    return pow(x, p - 2, p)


def _add(P, Q):
    x1, y1, z1, t1 = P
    x2, y2, z2, t2 = Q
    A = (y1 - x1) * (y2 - x2) % p
    B = (y1 + x1) * (y2 + x2) % p
    C = t1 * 2 * d * t2 % p
    D = z1 * 2 * z2 % p
    E, F, G, H = B - A, D - C, D + C, B + A
    return (E * F % p, G * H % p, F * G % p, E * H % p)


def _mul(s, P):
    Q = (0, 1, 1, 0)
    while s > 0:
        if s & 1:
            Q = _add(Q, P)
        P = _add(P, P)
        s >>= 1
    return Q


def _eq(P, Q):
    return (P[0] * Q[2] - Q[0] * P[2]) % p == 0 and (P[1] * Q[2] - Q[1] * P[2]) % p == 0


_SQRT_M1 = pow(2, (p - 1) // 4, p)


def _recover_x(y, sign):
    if y >= p:
        return None
    x2 = (y * y - 1) * _inv(d * y * y + 1)
    if x2 == 0:
        return None if sign else 0
    x = pow(x2, (p + 3) // 8, p)
    if (x * x - x2) % p != 0:
        x = x * _SQRT_M1 % p
    if (x * x - x2) % p != 0:
        return None
    if (x & 1) != sign:
        x = p - x
    return x


def _decompress(s):
    y = int.from_bytes(s, "little")
    sign = y >> 255
    y &= (1 << 255) - 1
    x = _recover_x(y, sign)
    return None if x is None else (x, y, 1, x * y % p)


_GY = 4 * _inv(5) % p
_G = (_recover_x(_GY, 0), _GY, 1, _recover_x(_GY, 0) * _GY % p)
_IDENT = (0, 1, 1, 0)


def _small_order(P):
    return _eq(_mul(8, P), _IDENT)


def ed25519_verify(pub, msg, sig):
    if len(pub) != 32 or len(sig) != 64:
        return False
    A = _decompress(pub)
    R = _decompress(sig[:32])
    if A is None or R is None or _small_order(A) or _small_order(R):
        return False
    s = int.from_bytes(sig[32:], "little")
    if s >= L:
        return False
    h = int.from_bytes(hashlib.sha512(sig[:32] + pub + msg).digest(), "little") % L
    return _eq(_mul(s, _G), _add(R, _mul(h, A)))


def ed25519_public(seed):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return _compress(_mul(a, _G))


def ed25519_sign(seed, msg):
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    pub = _compress(_mul(a, _G))
    r = int.from_bytes(hashlib.sha512(h[32:] + msg).digest(), "little") % L
    R = _compress(_mul(r, _G))
    k = int.from_bytes(hashlib.sha512(R + pub + msg).digest(), "little") % L
    return R + ((r + k * a) % L).to_bytes(32, "little")


def _compress(P):
    zi = _inv(P[2])
    x, y = P[0] * zi % p, P[1] * zi % p
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


# ---- hashes ----
def b2b(data):
    return hashlib.blake2b(data, digest_size=32).digest()


def sha256(data):
    return hashlib.sha256(data).digest()


def tx_hash(tx):
    return b2b(TXHASH_TAG + tx)


# ---- encoders (from the node's JSON, as served by /cryptarchia/blocks) ----
def enc_inscription(p):
    ins = bytes.fromhex(p["inscription"])
    return (bytes.fromhex(p["channel_id"]) + struct.pack("<I", len(ins)) + ins + bytes.fromhex(p["parent"])
            + bytes.fromhex(p["signer"]))


def enc_transfer(p):
    out = bytes([len(p["inputs"])]) + b"".join(bytes.fromhex(i) for i in p["inputs"])
    out += bytes([len(p["outputs"])])
    for o in p["outputs"]:
        out += struct.pack("<Q", o["value"]) + bytes.fromhex(o["pk"])
    return out


def enc_config(p):
    keys = p["keys"]
    out = bytes.fromhex(p["channel"]) + bytes.fromhex(p["parent"]) + struct.pack("<H", len(keys))
    out += b"".join(bytes.fromhex(k) for k in keys)
    out += struct.pack("<IIHH", int(p["posting_timeframe"]), int(p["posting_timeout"]),
                       int(p["configuration_threshold"]), int(p["transfer_threshold"]))
    return out


ENCODERS = {OP_INSCRIBE: enc_inscription, OP_TRANSFER: enc_transfer, OP_CONFIG: enc_config}


def encode_tx(mantle_tx, fork_digest=None):
    """The canonical transaction bytes the hash covers. `fork_digest` None = the 0.3.4 format."""
    ops = mantle_tx["ops"]
    out = b"" if fork_digest is None else bytes(fork_digest)
    out += bytes([len(ops)])
    for op in ops:
        code = op["opcode"]
        if code not in ENCODERS:
            raise ValueError(f"opcode {code} has no encoder here")
        out += bytes([code]) + ENCODERS[code](op["payload"])
    return out


# ---- decoders over canonical bytes ----
def parse_post(tx, fork_digest=None):
    """(tx hash, dict) of a transaction whose first op is a ChannelInscribe."""
    off = 0
    if fork_digest is not None:
        if tx[:32] != bytes(fork_digest):
            raise ValueError("wrong era")
        off = 32
    if len(tx) < off + 2 or tx[off] == 0 or tx[off + 1] != OP_INSCRIBE:
        raise ValueError("first op is not an inscription")
    body = tx[off + 2:]
    (n,) = struct.unpack_from("<I", body, 32)
    end = 36 + n + 64
    if len(body) < end:
        raise ValueError("short inscription")
    op = body[:end]
    return tx_hash(tx), {
        "channel": op[:32], "payload": op[36:36 + n], "parent": op[36 + n:68 + n],
        "signer": op[68 + n:100 + n], "msg_id": b2b(op),
    }


def parse_config(tx, fork_digest=None):
    off = 0
    if fork_digest is not None:
        if tx[:32] != bytes(fork_digest):
            raise ValueError("wrong era")
        off = 32
    if len(tx) < off + 2 or tx[off] == 0 or tx[off + 1] != OP_CONFIG:
        raise ValueError("first op is not a channel config")
    body = tx[off + 2:]
    (n,) = struct.unpack_from("<H", body, 64)
    end = 66 + 32 * n + 12
    op = body[:end]
    tf, to, ct, tt = struct.unpack_from("<IIHH", op, 66 + 32 * n)
    return tx_hash(tx), {
        "channel": op[:32], "parent": op[32:64], "keys": [op[66 + 32 * i:98 + 32 * i] for i in range(n)],
        "posting_timeframe": tf, "posting_timeout": to, "configuration_threshold": ct,
        "transfer_threshold": tt, "id": b2b(op),
    }


def lez_block(payload):
    """(block_id, prev, hash, hash_ok) of a borsh LEZ block, or None if too short."""
    if len(payload) < 81:
        return None
    (bid,) = struct.unpack_from("<Q", payload, 0)
    prev, h = payload[8:40], payload[40:72]
    ok = sha256(LEZ_BLOCK_PREFIX + payload[0:40] + payload[72:-1]) == h
    return bid, prev, h, ok


def committee_hash(channel, config_id, threshold, keys):
    return sha256(COMMITTEE_TAG + channel + config_id + struct.pack(">HH", threshold, len(keys)) + b"".join(keys))


def run_hash(run):
    """run: [(signer index or 0xffff, counted, msg_id)] in order."""
    return sha256(RUN_TAG + b"".join((s | (int(c) << 16)).to_bytes(32, "big") + m for s, c, m in run))
