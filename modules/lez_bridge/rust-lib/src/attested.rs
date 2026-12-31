// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pure builders and checks for attested (v8 / RFP-021 light-client) private claims.
//!
//! Formats match `lez-bridge claim-attested --emit-call` and the golden vector
//! `testdata/attested-claim-v1.json` byte for byte:
//! 1. Ethereum execution header RLP encoding + Keccak-256 hash check against the anchor block hash.
//! 2. `isDepositRoot[root]` mapping slot key `keccak256(root || u256(deposit_root_slot))`.
//! 3. `eth_getProof` validation and Borsh serialization (`StorageProof`).
//! 4. Borsh serialization of `Message::Instruction(Instruction::ClaimAttested { ... })` with the
//!    wallet's 16,384-byte private-call limit.
//! 5. Commitment, nullifier, one-time recipient opening, and PDA seeds/addresses.
//! 6. Names Wallet `propose_private_call` JSON (unsponsored, sponsored, and reveal-recipient).

use crate::config::{Deployment, DEFAULT_MAX_FEE};
use crate::lez::{self, AttestSource, BridgeConfig, TokenEntry, ANCHOR_KIND_BLOCK_HASH, CONFIG_SEED};
use crate::relayed::{self, refuse, Refusal};
use crate::util::{self, eth_address, hex0x, hex32, hex_bytes, keccak, sha256, to_hex};
use crate::wallet;
use serde_json::{json, Value};

/// The Names Wallet's private-call message size cap in bytes.
pub const MAX_PRIVATE_MESSAGE_BYTES: usize = 16_384;
/// Default Solidity storage slot of `isDepositRoot` in the bridge vault (v2–v8).
pub const DEFAULT_DEPOSIT_ROOT_SLOT: u64 = 83;

// ── 1. RLP & Ethereum execution header ─────────────────────────────────

fn rlp_len(n: usize, base: u8) -> Vec<u8> {
    if n < 56 {
        vec![base + n as u8]
    } else {
        let be = minimal_usize_be(n);
        let mut out = Vec::with_capacity(1 + be.len());
        out.push(base + 55 + be.len() as u8);
        out.extend_from_slice(&be);
        out
    }
}

fn minimal_usize_be(n: usize) -> Vec<u8> {
    let raw = n.to_be_bytes();
    let first = raw.iter().position(|&b| b != 0).unwrap_or(raw.len());
    raw[first..].to_vec()
}

fn rlp_bytes(b: &[u8]) -> Vec<u8> {
    if b.len() == 1 && b[0] < 0x80 {
        return vec![b[0]];
    }
    let mut out = rlp_len(b.len(), 0x80);
    out.extend_from_slice(b);
    out
}

fn parse_hex_quantity_be(text: &str, field: &str) -> Result<Vec<u8>, String> {
    let t = text.trim();
    let body = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("header field {field} is not a hex integer: {text}"));
    }
    let stripped = body.trim_start_matches('0');
    if stripped.is_empty() {
        return Ok(Vec::new());
    }
    let padded = if stripped.len() % 2 == 1 { format!("0{stripped}") } else { stripped.to_owned() };
    hex_bytes(&padded).map_err(|e| format!("header field {field}: {e}"))
}

fn header_object(v: &Value) -> Result<&Value, String> {
    let Some(map) = v.as_object() else {
        return Err("Ethereum block header is not a JSON object".to_owned());
    };
    if let Some(res) = map.get("result") {
        // Only unwrap a raw JSON-RPC envelope (jsonrpc + result, no header fields),
        // never an already-unwrapped header object carrying a nested `result` field.
        let is_rpc_envelope = map.contains_key("jsonrpc")
            && map.keys().all(|k| matches!(k.as_str(), "jsonrpc" | "id" | "result" | "_about"));
        if !is_rpc_envelope {
            return Err("Ethereum block header has unexpected nested result field".to_owned());
        }
        let Some(inner) = res.as_object() else {
            return Err("Ethereum block header result is not a JSON object".to_owned());
        };
        if inner.contains_key("result") {
            return Err("Ethereum block header has unexpected nested result field".to_owned());
        }
        return Ok(res);
    }
    Ok(v)
}

/// Encodes an `eth_getBlockByHash` header JSON into its canonical Ethereum execution header RLP
/// (all fields through Amsterdam; optional fields included only when present and non-null).
pub fn encode_header_rlp(header_json: &Value) -> Result<Vec<u8>, String> {
    let h = header_object(header_json)?;
    let data_field = |k: &str| -> Result<Vec<u8>, String> {
        let s = h.get(k).and_then(Value::as_str).ok_or_else(|| format!("header is missing byte field {k}"))?;
        let raw = hex_bytes(s).map_err(|e| format!("header field {k}: {e}"))?;
        Ok(rlp_bytes(&raw))
    };
    let int_field = |k: &str| -> Result<Vec<u8>, String> {
        let s = h.get(k).and_then(Value::as_str).ok_or_else(|| format!("header is missing integer field {k}"))?;
        let raw = parse_hex_quantity_be(s, k)?;
        Ok(rlp_bytes(&raw))
    };

    let mut payload = Vec::with_capacity(640);
    for k in ["parentHash", "sha3Uncles", "miner", "stateRoot", "transactionsRoot", "receiptsRoot", "logsBloom"] {
        payload.extend_from_slice(&data_field(k)?);
    }
    for k in ["difficulty", "number", "gasLimit", "gasUsed", "timestamp"] {
        payload.extend_from_slice(&int_field(k)?);
    }
    for k in ["extraData", "mixHash", "nonce"] {
        payload.extend_from_slice(&data_field(k)?);
    }
    payload.extend_from_slice(&int_field("baseFeePerGas")?);

    for (k, is_int) in [
        ("withdrawalsRoot", false),
        ("blobGasUsed", true),
        ("excessBlobGas", true),
        ("parentBeaconBlockRoot", false),
        ("requestsHash", false),
        ("blockAccessListHash", false),
        ("slotNumber", true),
    ] {
        if let Some(v) = h.get(k) {
            if !v.is_null() {
                if is_int {
                    payload.extend_from_slice(&int_field(k)?);
                } else {
                    payload.extend_from_slice(&data_field(k)?);
                }
            }
        }
    }

    let mut out = rlp_len(payload.len(), 0xc0);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Encodes `header_json` as RLP and verifies that `keccak256(rlp) == expected_block_hash`.
pub fn verified_header_rlp(header_json: &Value, expected_block_hash: &[u8; 32]) -> Result<Vec<u8>, Refusal> {
    let rlp = encode_header_rlp(header_json).map_err(|e| Refusal { code: "proof_invalid", message: e })?;
    let got = keccak(&rlp);
    if got != *expected_block_hash {
        return refuse(
            "proof_invalid",
            format!(
                "the Ethereum block header hashes to {}, not the light client's anchor {}",
                hex0x(&got),
                hex0x(expected_block_hash),
            ),
        );
    }
    Ok(rlp)
}

/// Like [`verified_header_rlp`], for callers that already unwrapped the JSON-RPC `result`
/// (e.g. `eth_getBlockByHash`): refuses any nested `result` or `jsonrpc` envelope.
pub fn verified_header_rlp_object(header_json: &Value, expected_block_hash: &[u8; 32]) -> Result<Vec<u8>, Refusal> {
    if header_json.get("result").is_some() || header_json.get("jsonrpc").is_some() {
        return refuse(
            "proof_invalid",
            "Ethereum block header has unexpected nested result or jsonrpc field",
        );
    }
    verified_header_rlp(header_json, expected_block_hash)
}

/// Verifies already-encoded header RLP bytes hash to `expected_block_hash`.
pub fn check_header_rlp_bytes(header_rlp: &[u8], expected_block_hash: &[u8; 32]) -> Result<(), Refusal> {
    let got = keccak(header_rlp);
    if got != *expected_block_hash {
        return refuse(
            "proof_invalid",
            format!(
                "the saved Ethereum block header hashes to {}, not the light client's anchor {}",
                hex0x(&got),
                hex0x(expected_block_hash),
            ),
        );
    }
    Ok(())
}

// ── RLP decoding & header stateRoot ────────────────────────────────────

enum RlpItem<'a> {
    Bytes(&'a [u8]),
    List { raw: &'a [u8], payload: &'a [u8] },
}

fn parse_rlp_be_len(bytes: &[u8]) -> Result<usize, String> {
    if bytes.is_empty() {
        return Err("empty RLP length".to_owned());
    }
    if bytes[0] == 0 {
        return Err("non-canonical RLP length with leading zero".to_owned());
    }
    if bytes.len() > std::mem::size_of::<usize>() {
        return Err("RLP length overflows usize".to_owned());
    }
    let mut n = 0usize;
    for &b in bytes {
        n = (n << 8) | (b as usize);
    }
    Ok(n)
}

fn decode_rlp_item(input: &[u8]) -> Result<(RlpItem<'_>, &[u8]), String> {
    let &first = input.first().ok_or_else(|| "unexpected end of RLP".to_owned())?;
    match first {
        0x00..=0x7f => Ok((RlpItem::Bytes(&input[..1]), &input[1..])),
        0x80..=0xb7 => {
            let len = (first - 0x80) as usize;
            let end = 1usize.checked_add(len).ok_or_else(|| "RLP string length overflow".to_owned())?;
            if input.len() < end {
                return Err("truncated RLP short string".to_owned());
            }
            if len == 1 && input[1] < 0x80 {
                return Err("non-canonical single-byte RLP string".to_owned());
            }
            Ok((RlpItem::Bytes(&input[1..end]), &input[end..]))
        }
        0xb8..=0xbf => {
            let lol = (first - 0xb7) as usize;
            let hdr = 1 + lol;
            if input.len() < hdr {
                return Err("truncated RLP long string length".to_owned());
            }
            let len = parse_rlp_be_len(&input[1..hdr])?;
            if len < 56 {
                return Err("non-canonical RLP long string shorter than 56 bytes".to_owned());
            }
            let end = hdr.checked_add(len).ok_or_else(|| "RLP long string length overflow".to_owned())?;
            if input.len() < end {
                return Err("truncated RLP long string".to_owned());
            }
            Ok((RlpItem::Bytes(&input[hdr..end]), &input[end..]))
        }
        0xc0..=0xf7 => {
            let len = (first - 0xc0) as usize;
            let end = 1usize.checked_add(len).ok_or_else(|| "RLP list length overflow".to_owned())?;
            if input.len() < end {
                return Err("truncated RLP short list".to_owned());
            }
            Ok((
                RlpItem::List {
                    raw: &input[..end],
                    payload: &input[1..end],
                },
                &input[end..],
            ))
        }
        0xf8..=0xff => {
            let lol = (first - 0xf7) as usize;
            let hdr = 1 + lol;
            if input.len() < hdr {
                return Err("truncated RLP long list length".to_owned());
            }
            let len = parse_rlp_be_len(&input[1..hdr])?;
            if len < 56 {
                return Err("non-canonical RLP long list shorter than 56 bytes".to_owned());
            }
            let end = hdr.checked_add(len).ok_or_else(|| "RLP long list length overflow".to_owned())?;
            if input.len() < end {
                return Err("truncated RLP long list".to_owned());
            }
            Ok((
                RlpItem::List {
                    raw: &input[..end],
                    payload: &input[hdr..end],
                },
                &input[end..],
            ))
        }
    }
}

fn decode_rlp_exact(input: &[u8]) -> Result<RlpItem<'_>, String> {
    let (item, rest) = decode_rlp_item(input)?;
    if !rest.is_empty() {
        return Err("trailing bytes after RLP item".to_owned());
    }
    Ok(item)
}

fn decode_rlp_list(mut payload: &[u8]) -> Result<Vec<RlpItem<'_>>, String> {
    let mut items = Vec::new();
    while !payload.is_empty() {
        let (item, rest) = decode_rlp_item(payload)?;
        items.push(item);
        payload = rest;
    }
    Ok(items)
}

/// Extracts `stateRoot` (item 3, 32 bytes) from a canonical Ethereum execution header RLP.
pub fn state_root_from_header_rlp(header_rlp: &[u8]) -> Result<[u8; 32], Refusal> {
    let payload = match decode_rlp_exact(header_rlp) {
        Ok(RlpItem::List { payload, .. }) => payload,
        Ok(RlpItem::Bytes(_)) => return refuse("proof_invalid", "Ethereum block header RLP is not a list"),
        Err(e) => return refuse("proof_invalid", format!("Ethereum block header RLP is malformed: {e}")),
    };
    let items = decode_rlp_list(payload)
        .map_err(|e| Refusal { code: "proof_invalid", message: format!("Ethereum block header RLP is malformed: {e}") })?;
    if items.len() < 15 {
        return refuse("proof_invalid", format!("Ethereum block header RLP has only {} items (expected at least 15)", items.len()));
    }
    match items[3] {
        RlpItem::Bytes(b) if b.len() == 32 => {
            let mut out = [0u8; 32];
            out.copy_from_slice(b);
            Ok(out)
        }
        _ => refuse("proof_invalid", "Ethereum block header RLP stateRoot (item 3) is not a 32-byte string"),
    }
}

/// Extracts the block `number` (item 8, canonical minimal big-endian `u64`) from an Ethereum
/// execution header RLP.
pub fn block_number_from_header_rlp(header_rlp: &[u8]) -> Result<u64, Refusal> {
    let payload = match decode_rlp_exact(header_rlp) {
        Ok(RlpItem::List { payload, .. }) => payload,
        Ok(RlpItem::Bytes(_)) => return refuse("proof_invalid", "Ethereum block header RLP is not a list"),
        Err(e) => return refuse("proof_invalid", format!("Ethereum block header RLP is malformed: {e}")),
    };
    let items = decode_rlp_list(payload)
        .map_err(|e| Refusal { code: "proof_invalid", message: format!("Ethereum block header RLP is malformed: {e}") })?;
    if items.len() < 15 {
        return refuse("proof_invalid", format!("Ethereum block header RLP has only {} items (expected at least 15)", items.len()));
    }
    match items[8] {
        RlpItem::Bytes(b) => {
            if b.len() > 8 {
                return refuse("proof_invalid", "Ethereum block header RLP number (item 8) overflows u64");
            }
            if !b.is_empty() && b[0] == 0 {
                return refuse("proof_invalid", "Ethereum block header RLP number (item 8) has non-canonical leading zero");
            }
            let mut n = 0u64;
            for &byte in b {
                n = (n << 8) | (byte as u64);
            }
            Ok(n)
        }
        RlpItem::List { .. } => refuse("proof_invalid", "Ethereum block header RLP number (item 8) is not a byte string"),
    }
}

// ── 2. Mapping slot key ────────────────────────────────────────────────

/// Solidity mapping slot key `keccak256(root || u256(deposit_root_slot))` for `isDepositRoot[root]`.
pub fn deposit_root_slot_key(root: &[u8; 32], deposit_root_slot: u64) -> [u8; 32] {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(root);
    buf[56..64].copy_from_slice(&deposit_root_slot.to_be_bytes());
    keccak(&buf)
}

// ── 3. Storage proof (`eth_getProof`) ──────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedStorageProof {
    pub nonce: u64,
    pub balance: [u8; 32],
    pub storage_root: [u8; 32],
    pub code_hash: [u8; 32],
    pub account_nodes: Vec<Vec<u8>>,
    pub value: [u8; 32],
    pub storage_nodes: Vec<Vec<u8>>,
}

fn hex_word32(text: &str, what: &str) -> Result<[u8; 32], Refusal> {
    let t = text.trim();
    let body = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if body.is_empty() || body.len() > 64 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return refuse("proof_invalid", format!("storage proof {what} is not a 32-byte hex word: {text}"));
    }
    let padded = format!("{body:0>64}");
    let bytes = hex_bytes(&padded).map_err(|e| Refusal { code: "proof_invalid", message: format!("storage proof {what}: {e}") })?;
    bytes
        .try_into()
        .map_err(|_| Refusal { code: "proof_invalid", message: format!("storage proof {what} is not 32 bytes") })
}

fn hex_u64(text: &str, what: &str) -> Result<u64, Refusal> {
    let t = text.trim();
    let body = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    if body.is_empty() || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return refuse("proof_invalid", format!("storage proof {what} is not a hex u64: {text}"));
    }
    u64::from_str_radix(body, 16).map_err(|_| Refusal { code: "proof_invalid", message: format!("storage proof {what} overflows u64: {text}") })
}

fn hex_nodes(v: &Value, what: &str) -> Result<Vec<Vec<u8>>, Refusal> {
    let arr = v.as_array().ok_or_else(|| Refusal { code: "proof_invalid", message: format!("storage proof is missing {what}") })?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let s = item.as_str().ok_or_else(|| Refusal { code: "proof_invalid", message: format!("storage proof {what}[{i}] is not hex text") })?;
        let bytes = hex_bytes(s).map_err(|e| Refusal { code: "proof_invalid", message: format!("storage proof {what}[{i}]: {e}") })?;
        out.push(bytes);
    }
    Ok(out)
}

/// Validates an `eth_getProof` JSON response (either the full JSON-RPC envelope or the bare
/// `result` object) against `expected_vault`, `expected_slot`, and `value == 1`.
pub fn parse_and_check_storage_proof(
    proof_json: &Value,
    expected_vault: &[u8; 20],
    expected_slot: &[u8; 32],
) -> Result<ParsedStorageProof, Refusal> {
    let p = proof_json.get("result").filter(|r| r.is_object()).unwrap_or(proof_json);
    if !p.is_object() {
        return refuse("proof_invalid", "eth_getProof response is not a JSON object");
    }
    let addr_str = p["address"].as_str().ok_or_else(|| Refusal { code: "proof_invalid", message: "eth_getProof response has no address".to_owned() })?;
    let addr = eth_address(addr_str).map_err(|e| Refusal { code: "proof_invalid", message: format!("eth_getProof address: {e}") })?;
    if addr != *expected_vault {
        return refuse(
            "proof_invalid",
            format!("storage proof is for {}, not the bridge vault {}", hex0x(&addr), hex0x(expected_vault)),
        );
    }
    let sp_list = p["storageProof"]
        .as_array()
        .ok_or_else(|| Refusal { code: "proof_invalid", message: "eth_getProof response has no storageProof list".to_owned() })?;
    let sp = sp_list
        .first()
        .ok_or_else(|| Refusal { code: "proof_invalid", message: "eth_getProof storageProof list is empty".to_owned() })?;
    let key_str = sp["key"].as_str().ok_or_else(|| Refusal { code: "proof_invalid", message: "storageProof[0] has no key".to_owned() })?;
    let key = hex_word32(key_str, "storageProof[0].key")?;
    if key != *expected_slot {
        return refuse(
            "proof_invalid",
            format!("storage proof key {} does not match expected slot {}", hex0x(&key), hex0x(expected_slot)),
        );
    }
    let val_str = sp["value"].as_str().ok_or_else(|| Refusal { code: "proof_invalid", message: "storageProof[0] has no value".to_owned() })?;
    let value = hex_word32(val_str, "storageProof[0].value")?;
    let mut one = [0u8; 32];
    one[31] = 1;
    if value != one {
        return refuse(
            "proof_invalid",
            format!("storage proof value for isDepositRoot[root] is {}, expected 1", hex0x(&value)),
        );
    }
    let nonce_str = p["nonce"].as_str().ok_or_else(|| Refusal { code: "proof_invalid", message: "eth_getProof has no nonce".to_owned() })?;
    let nonce = hex_u64(nonce_str, "nonce")?;
    let balance = hex_word32(p["balance"].as_str().unwrap_or_default(), "balance")?;
    let storage_root = hex_word32(p["storageHash"].as_str().unwrap_or_default(), "storageHash")?;
    let code_hash = hex_word32(p["codeHash"].as_str().unwrap_or_default(), "codeHash")?;
    let account_nodes = hex_nodes(&p["accountProof"], "accountProof")?;
    let storage_nodes = hex_nodes(&sp["proof"], "storageProof[0].proof")?;
    Ok(ParsedStorageProof { nonce, balance, storage_root, code_hash, account_nodes, value, storage_nodes })
}

fn minimal_be_slice(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first..]
}

fn key_nibbles(key_hash: &[u8; 32]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, &b) in key_hash.iter().enumerate() {
        out[2 * i] = b >> 4;
        out[2 * i + 1] = b & 0x0f;
    }
    out
}

fn decode_hex_prefix(hp: &[u8], part: &str) -> Result<(bool, Vec<u8>), Refusal> {
    let &first = hp.first().ok_or_else(|| Refusal {
        code: "proof_invalid",
        message: format!("{part} has an empty hex-prefix path"),
    })?;
    let flag = first >> 4;
    let low = first & 0x0f;
    let (is_leaf, odd) = match flag {
        0 => (false, false),
        1 => (false, true),
        2 => (true, false),
        3 => (true, true),
        _ => {
            return refuse(
                "proof_invalid",
                format!("{part} has invalid hex-prefix flag {flag}"),
            );
        }
    };
    if !odd && low != 0 {
        return refuse(
            "proof_invalid",
            format!("{part} has non-zero padding nibble in even hex-prefix path"),
        );
    }
    let mut nibbles = Vec::with_capacity(hp.len() * 2);
    if odd {
        nibbles.push(low);
    }
    for &b in &hp[1..] {
        nibbles.push(b >> 4);
        nibbles.push(b & 0x0f);
    }
    Ok((is_leaf, nibbles))
}

fn walk_mpt(root: &[u8; 32], key_hash: &[u8; 32], nodes: &[Vec<u8>], part: &str) -> Result<Vec<u8>, Refusal> {
    let Some(first) = nodes.first() else {
        return refuse("proof_invalid", format!("{part} has no trie nodes"));
    };
    if keccak(first) != *root {
        return refuse("proof_invalid", format!("{part} root node does not match the expected trie root"));
    }
    let mut cur_payload = match decode_rlp_exact(first) {
        Ok(RlpItem::List { payload, .. }) => payload,
        Ok(RlpItem::Bytes(_)) => return refuse("proof_invalid", format!("{part} root node is not an RLP list")),
        Err(e) => return refuse("proof_invalid", format!("{part} root node is malformed: {e}")),
    };
    let nibbles = key_nibbles(key_hash);
    let mut pos = 0usize;
    let mut idx = 1usize;

    loop {
        let items = decode_rlp_list(cur_payload)
            .map_err(|e| Refusal { code: "proof_invalid", message: format!("{part} contains a malformed node: {e}") })?;
        match items.len() {
            17 => {
                if pos >= 64 {
                    return refuse("proof_invalid", format!("{part} path is longer than 64 nibbles"));
                }
                let nibble = nibbles[pos] as usize;
                pos += 1;
                cur_payload = follow_mpt_child(&items[nibble], nodes, &mut idx, part)?;
            }
            2 => {
                let hp = match items[0] {
                    RlpItem::Bytes(b) => b,
                    RlpItem::List { .. } => {
                        return refuse("proof_invalid", format!("{part} node path is not an RLP byte string"));
                    }
                };
                let (is_leaf, path) = decode_hex_prefix(hp, part)?;
                if pos + path.len() > 64 {
                    return refuse("proof_invalid", format!("{part} path is longer than 64 nibbles"));
                }
                if &nibbles[pos..pos + path.len()] != path.as_slice() {
                    return refuse("proof_invalid", format!("{part} key path leaves the trie"));
                }
                pos += path.len();
                if is_leaf {
                    if pos != 64 {
                        return refuse("proof_invalid", format!("{part} leaf ended at {pos} nibbles instead of 64"));
                    }
                    if idx != nodes.len() {
                        return refuse(
                            "proof_invalid",
                            format!("{part} has {} extra node(s) left over after the leaf", nodes.len() - idx),
                        );
                    }
                    return match items[1] {
                        RlpItem::Bytes(val) => Ok(val.to_vec()),
                        RlpItem::List { .. } => refuse("proof_invalid", format!("{part} leaf value is not an RLP byte string")),
                    };
                }
                if path.is_empty() {
                    return refuse("proof_invalid", format!("{part} extension node has an empty path"));
                }
                cur_payload = follow_mpt_child(&items[1], nodes, &mut idx, part)?;
            }
            n => {
                return refuse("proof_invalid", format!("{part} contains a malformed node with {n} items (expected 2 or 17)"));
            }
        }
    }
}

fn follow_mpt_child<'a>(
    child: &RlpItem<'a>,
    nodes: &'a [Vec<u8>],
    idx: &mut usize,
    part: &str,
) -> Result<&'a [u8], Refusal> {
    match *child {
        RlpItem::Bytes(b) if b.is_empty() => {
            refuse("proof_invalid", format!("{part} key is absent in the trie"))
        }
        RlpItem::Bytes(b) if b.len() == 32 => {
            let Some(next) = nodes.get(*idx) else {
                return refuse("proof_invalid", format!("{part} is missing the next trie node"));
            };
            *idx += 1;
            if keccak(next).as_slice() != b {
                return refuse("proof_invalid", format!("{part} child node hash does not match parent reference"));
            }
            match decode_rlp_exact(next) {
                Ok(RlpItem::List { payload, .. }) => Ok(payload),
                Ok(RlpItem::Bytes(_)) => refuse("proof_invalid", format!("{part} child node is not an RLP list")),
                Err(e) => refuse("proof_invalid", format!("{part} child node is malformed: {e}")),
            }
        }
        RlpItem::List { raw, payload } if raw.len() < 32 => Ok(payload),
        RlpItem::List { .. } => {
            refuse("proof_invalid", format!("{part} has an oversized embedded child node"))
        }
        RlpItem::Bytes(b) => {
            refuse("proof_invalid", format!("{part} has a malformed child reference of {} bytes", b.len()))
        }
    }
}

/// Walks the Ethereum secure Merkle-Patricia tries from `state_root` to `vault`'s account leaf
/// (checking `nonce`, `balance`, `storageRoot`, `codeHash`), then from that `storageRoot` to
/// `slot`'s storage leaf (checking `proof.value`).
pub fn verify_proof_trie(
    state_root: &[u8; 32],
    vault: &[u8; 20],
    slot: &[u8; 32],
    proof: &ParsedStorageProof,
) -> Result<(), Refusal> {
    // 1. Account trie: key = keccak256(vault)
    let account_key = keccak(vault);
    let account_rlp = walk_mpt(state_root, &account_key, &proof.account_nodes, "account proof")?;
    let account_payload = match decode_rlp_exact(&account_rlp) {
        Ok(RlpItem::List { payload, .. }) => payload,
        Ok(RlpItem::Bytes(_)) => return refuse("proof_invalid", "account proof leaf value is not an RLP list"),
        Err(e) => return refuse("proof_invalid", format!("account proof leaf value is malformed: {e}")),
    };
    let fields = decode_rlp_list(account_payload).map_err(|e| Refusal {
        code: "proof_invalid",
        message: format!("account proof leaf fields are malformed: {e}"),
    })?;
    if fields.len() != 4 {
        return refuse("proof_invalid", format!("account proof leaf has {} fields (expected 4)", fields.len()));
    }
    fn expect_rlp_bytes<'a>(item: &RlpItem<'a>, what: &str) -> Result<&'a [u8], Refusal> {
        match *item {
            RlpItem::Bytes(b) => Ok(b),
            RlpItem::List { .. } => refuse("proof_invalid", format!("account proof {what} is not an RLP byte string")),
        }
    }
    let nonce_bytes = expect_rlp_bytes(&fields[0], "nonce")?;
    let balance_bytes = expect_rlp_bytes(&fields[1], "balance")?;
    let storage_root_bytes = expect_rlp_bytes(&fields[2], "storageRoot")?;
    let code_hash_bytes = expect_rlp_bytes(&fields[3], "codeHash")?;

    if nonce_bytes.first() == Some(&0) {
        return refuse("proof_invalid", "account proof nonce is not minimal big-endian");
    }
    let exp_nonce_raw = proof.nonce.to_be_bytes();
    if nonce_bytes != minimal_be_slice(&exp_nonce_raw) {
        return refuse("proof_invalid", "account proof nonce does not match proof field");
    }
    if balance_bytes.first() == Some(&0) {
        return refuse("proof_invalid", "account proof balance is not minimal big-endian");
    }
    if balance_bytes != minimal_be_slice(&proof.balance) {
        return refuse("proof_invalid", "account proof balance does not match proof field");
    }
    if storage_root_bytes.len() != 32 || storage_root_bytes != proof.storage_root.as_slice() {
        return refuse("proof_invalid", "account proof storageRoot does not match storageHash");
    }
    if code_hash_bytes.len() != 32 || code_hash_bytes != proof.code_hash.as_slice() {
        return refuse("proof_invalid", "account proof codeHash does not match proof field");
    }
    let mut verified_storage_root = [0u8; 32];
    verified_storage_root.copy_from_slice(storage_root_bytes);

    // 2. Storage trie: key = keccak256(slot)
    let storage_key = keccak(slot);
    let storage_val_rlp = walk_mpt(&verified_storage_root, &storage_key, &proof.storage_nodes, "storage proof")?;
    let storage_val_bytes = match decode_rlp_exact(&storage_val_rlp) {
        Ok(RlpItem::Bytes(b)) => b,
        Ok(RlpItem::List { .. }) => return refuse("proof_invalid", "storage proof leaf value is not an RLP byte string"),
        Err(e) => return refuse("proof_invalid", format!("storage proof leaf value is malformed: {e}")),
    };
    if storage_val_bytes.first() == Some(&0) || storage_val_bytes.len() > 32 {
        return refuse("proof_invalid", "storage proof leaf value is not minimal big-endian");
    }
    if storage_val_bytes != minimal_be_slice(&proof.value) {
        return refuse("proof_invalid", "storage proof leaf value does not match proof value");
    }
    Ok(())
}

/// Plain refusal wording when a proof RPC returns a proof that does not check out against the
/// anchored Ethereum block.
pub fn proof_mismatch_message(rpc: &str, detail: &str) -> String {
    format!(
        "The proof RPC ({rpc}) returned a proof that does not check out against the anchored Ethereum block ({detail}). Try another Ethereum proof RPC in Settings. Nothing was proposed."
    )
}

/// Builds a valid single-leaf synthetic `(state_root, eth_getProof JSON)` pair for tests.
#[cfg(test)]
pub(crate) fn synthetic_valid_proof_json(vault: &[u8; 20], slot: &[u8; 32], value: u64) -> ([u8; 32], Value) {
    fn rlp_list_from_encoded(items: &[Vec<u8>]) -> Vec<u8> {
        let mut payload = Vec::new();
        for it in items {
            payload.extend_from_slice(it);
        }
        let mut out = rlp_len(payload.len(), 0xc0);
        out.extend_from_slice(&payload);
        out
    }
    fn hex_prefix_leaf(nibbles: &[u8]) -> Vec<u8> {
        let odd = nibbles.len() % 2 == 1;
        let mut out = Vec::with_capacity(1 + nibbles.len() / 2);
        let mut i = 0;
        if odd {
            out.push((3u8 << 4) | nibbles[0]);
            i = 1;
        } else {
            out.push(2u8 << 4);
        }
        while i < nibbles.len() {
            out.push((nibbles[i] << 4) | nibbles[i + 1]);
            i += 2;
        }
        out
    }

    let val_be = value.to_be_bytes();
    let val_rlp = rlp_bytes(minimal_be_slice(&val_be));
    let storage_leaf = rlp_list_from_encoded(&[
        rlp_bytes(&hex_prefix_leaf(&key_nibbles(&keccak(slot)))),
        rlp_bytes(&val_rlp),
    ]);
    let storage_root = keccak(&storage_leaf);

    let nonce = 1u64;
    let nonce_be = nonce.to_be_bytes();
    let code_hash = [0x99u8; 32];
    let account_rlp = rlp_list_from_encoded(&[
        rlp_bytes(minimal_be_slice(&nonce_be)),
        rlp_bytes(&[]), // balance 0
        rlp_bytes(&storage_root),
        rlp_bytes(&code_hash),
    ]);
    let account_leaf = rlp_list_from_encoded(&[
        rlp_bytes(&hex_prefix_leaf(&key_nibbles(&keccak(vault)))),
        rlp_bytes(&account_rlp),
    ]);
    let state_root = keccak(&account_leaf);

    let proof_json = json!({
        "address": hex0x(vault),
        "nonce": format!("0x{nonce:x}"),
        "balance": "0x0",
        "storageHash": hex0x(&storage_root),
        "codeHash": hex0x(&code_hash),
        "accountProof": [hex0x(&account_leaf)],
        "storageProof": [{
            "key": hex0x(slot),
            "value": format!("0x{value:x}"),
            "proof": [hex0x(&storage_leaf)],
        }]
    });
    (state_root, proof_json)
}

fn push_bytes_vec(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn push_vec_of_bytes(out: &mut Vec<u8>, items: &[Vec<u8>]) {
    out.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for item in items {
        push_bytes_vec(out, item);
    }
}

/// Borsh encoding of `StorageProof`:
/// `account = { fields = { nonce u64, balance [32], storage_root [32], code_hash [32] }, nodes Vec<Vec<u8>> }`,
/// `value [32]`, `nodes Vec<Vec<u8>>`.
pub fn encode_storage_proof_borsh(proof: &ParsedStorageProof) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&proof.nonce.to_le_bytes());
    out.extend_from_slice(&proof.balance);
    out.extend_from_slice(&proof.storage_root);
    out.extend_from_slice(&proof.code_hash);
    push_vec_of_bytes(&mut out, &proof.account_nodes);
    out.extend_from_slice(&proof.value);
    push_vec_of_bytes(&mut out, &proof.storage_nodes);
    out
}

// ── 5. Formulas & Config checks ────────────────────────────────────────

/// One-time recipient opening: `sha256("RFP022/alias" || secret)`.
pub fn recipient_opening(secret: &[u8; 32]) -> [u8; 32] {
    sha256(&[b"RFP022/alias", secret])
}

/// `AccountId::blinded` domain prefix (LEZ v0.4.1): 32 bytes (`"/LEE/v0.3/AccountId/Blinded/"` + 4 zero bytes).
const BLINDED_ACCOUNT_PREFIX: &[u8; 32] = b"/LEE/v0.3/AccountId/Blinded/\0\0\0\0";

/// One-time blinded recipient account id:
/// `SHA256("/LEE/v0.3/AccountId/Blinded/\0\0\0\0" || claimer || opening)`.
pub fn recipient_one_time(claimer: &[u8; 32], opening: &[u8; 32]) -> [u8; 32] {
    sha256(&[BLINDED_ACCOUNT_PREFIX, claimer, opening])
}

/// Deposit commitment: `sha256("RFP022/dep" || secret || dest || token || u256(denom) || cfg_id)`.
pub fn commitment(secret: &[u8; 32], dest: &[u8; 32], eth_token: &[u8; 20], denom: u128, cfg_id: &[u8; 32]) -> [u8; 32] {
    wallet::deposit_commitment(secret, dest, eth_token, denom, cfg_id)
}

/// Claim nullifier: `sha256("RFP022/nfc" || secret || dest || token || u256(denom))`, where `dest`
/// is the claimer's own account id (never the one-time address).
pub fn nullifier(secret: &[u8; 32], dest: &[u8; 32], eth_token: &[u8; 20], denom: u128) -> [u8; 32] {
    relayed::claim_nullifier(secret, dest, eth_token, denom)
}

/// Checks that the secret and claim parameters reproduce the deposit's commitment in the vault.
pub fn check_commitment(
    secret: &[u8; 32],
    claimer: &[u8; 32],
    eth_token: &[u8; 20],
    denom: u128,
    cfg_id: &[u8; 32],
    vault_commitment: &[u8; 32],
) -> Result<(), Refusal> {
    let computed = commitment(secret, claimer, eth_token, denom, cfg_id);
    if computed != *vault_commitment {
        return refuse(
            "wrong_leaf",
            format!(
                "the claim secret and account do not match this deposit's commitment in the vault (computed {}, vault holds {})",
                hex0x(&computed),
                hex0x(vault_commitment),
            ),
        );
    }
    Ok(())
}

/// Checks that the on-chain LEZ `BridgeConfig` uses root source 1 (RFP-021 attestation), is not
/// a pre-fix (zero chain id) config, and agrees with `dep` on `cfg_id`, `vault`, `evm_chain_id`,
/// `lez_chain_id` (when pinned), `token_program`, `attest_program`, and `attest_instance`.
pub fn validate_attested_config(cfg: &BridgeConfig, dep: &Deployment) -> Result<AttestSource, Refusal> {
    if cfg.pre_fix() {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge on {} has no LEZ chain id (pre-fix config), which is refused for attested claims",
                dep.network,
            ),
        );
    }
    let dep_cfg_id = hex32(&dep.cfg_id).map_err(|e| Refusal { code: "cfg_mismatch", message: e })?;
    if cfg.cfg_id != dep_cfg_id {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge on {} has cfgId {}, not this deployment's {}",
                dep.network,
                hex0x(&cfg.cfg_id),
                dep.cfg_id,
            ),
        );
    }
    if cfg.vault != dep.vault {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge on {} is bound to vault {}, not this deployment's {}",
                dep.network,
                hex0x(&cfg.vault),
                hex0x(&dep.vault),
            ),
        );
    }
    if cfg.evm_chain_id != dep.chain_id {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge on {} is bound to Ethereum chain {}, not this deployment's {}",
                dep.network, cfg.evm_chain_id, dep.chain_id,
            ),
        );
    }
    if let Some(expected_chain_hex) = dep.bridge.get("lez_chain_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        let dep_lez_chain = hex32(expected_chain_hex).map_err(|e| Refusal {
            code: "cfg_mismatch",
            message: format!("the deployment's lez_chain_id is invalid: {e}"),
        })?;
        if cfg.lez_chain_id != dep_lez_chain {
            return refuse(
                "wrong_chain",
                format!(
                    "the bridge on {} has Logos chain id {}, not this deployment's {}",
                    dep.network,
                    hex0x(&cfg.lez_chain_id),
                    expected_chain_hex,
                ),
            );
        }
    }
    if lez::b58(&cfg.token_program) != dep.token_program {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge on {} mints through token program {}, not this deployment's {}",
                dep.network,
                lez::b58(&cfg.token_program),
                dep.token_program,
            ),
        );
    }
    let Some(src) = cfg.attest_source.clone().filter(|_| cfg.root_source == 1) else {
        return refuse(
            "cfg_mismatch",
            format!("the bridge on {} does not use an RFP-021 light-client attestation source (root_source={})", dep.network, cfg.root_source),
        );
    };
    let dep_attest_prog = util::lez_account(&dep.attest_program)
        .map_err(|e| Refusal { code: "cfg_mismatch", message: format!("the deployment's attest_program is invalid: {e}") })?;
    let dep_attest_inst = hex32(&dep.attest_instance)
        .map_err(|e| Refusal { code: "cfg_mismatch", message: format!("the deployment's attest_instance is invalid: {e}") })?;
    if src.attest_program != dep_attest_prog || src.attest_instance != dep_attest_inst {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge on {} uses light-client source ({}, {}), not this deployment's ({}, {})",
                dep.network,
                lez::b58(&src.attest_program),
                hex0x(&src.attest_instance),
                dep.attest_program,
                dep.attest_instance,
            ),
        );
    }
    Ok(src)
}

/// Checks global/per-token mint freezes and denomination registration on the bridge config.
pub fn check_token_and_freezes(
    cfg: &BridgeConfig,
    eth_token: &[u8; 20],
    denom_index: u32,
    denom: u128,
) -> Result<TokenEntry, Refusal> {
    if cfg.wound_down {
        return refuse("minting_ended", "Claims have ended on this bridge for good, so this deposit can't arrive on Logos. Keep its details: it can only be taken back on Ethereum. Nothing was proposed.");
    }
    if cfg.mint_frozen {
        return refuse("minting_frozen", "Claims are paused on this bridge (all tokens): try again once the admin unfreezes it. Nothing was proposed.");
    }
    let tok = cfg
        .tokens
        .iter()
        .find(|t| t.eth_token == *eth_token && t.registered)
        .ok_or_else(|| Refusal {
            code: "token_not_registered",
            message: "This deposit's token is not registered on this bridge.".to_owned(),
        })?
        .clone();
    if tok.mint_frozen {
        return refuse("minting_frozen_token", "Claims of this token are paused: try again once the admin unfreezes it. Nothing was proposed.");
    }
    match tok.denoms.get(denom_index as usize) {
        None => return refuse("bad_denomination", "This deposit names a denomination index the bridge does not have."),
        Some(&v) if v != denom => {
            return refuse(
                "wrong_amount",
                format!("This deposit's amount ({denom}) does not match the bridge's denomination ({v})."),
            );
        }
        Some(_) => {}
    }
    Ok(tok)
}

/// Refuses when the bridge config's token `definition` differs from the deployment entry's pinned
/// token definition (when one is pinned for `tok.eth_token`).
pub fn check_token_definition(tok: &TokenEntry, dep: &Deployment) -> Result<(), Refusal> {
    let Some(entry) = dep.tokens.iter().find(|t| t.eth_token == tok.eth_token) else {
        return Ok(());
    };
    let pinned_str = entry.definition.trim();
    if pinned_str.is_empty() {
        return Ok(());
    }
    let pinned = util::lez_account(pinned_str).map_err(|e| Refusal {
        code: "cfg_mismatch",
        message: format!("the deployment's pinned token definition for {} is invalid: {e}", entry.symbol),
    })?;
    if tok.definition != pinned {
        return refuse(
            "cfg_mismatch",
            format!(
                "the bridge's token definition {} for {} differs from this deployment's pinned token {}",
                lez::b58(&tok.definition),
                entry.symbol,
                pinned_str,
            ),
        );
    }
    Ok(())
}

// ── 4. ClaimAttested message (Borsh) ───────────────────────────────────

pub struct ClaimAttestedMessage<'a> {
    pub eth_token: &'a [u8; 20],
    pub denom_index: u32,
    pub denom: u128,
    pub root: &'a [u8; 32],
    pub leaf_index: u64,
    pub path: &'a [[u8; 32]],
    pub secret: &'a [u8; 32],
    pub cfg_id: &'a [u8; 32],
    pub source: &'a AttestSource,
    pub vault: &'a [u8; 20],
    pub evm_chain_id: u64,
    pub anchor_block_hash: &'a [u8; 32],
    pub header_rlp: &'a [u8],
    pub proof: &'a ParsedStorageProof,
    pub recipient_opening: Option<[u8; 32]>,
}

/// Borsh of `Message::Instruction(Instruction::ClaimAttested { ... })`.
/// Refuses a message over [`MAX_PRIVATE_MESSAGE_BYTES`] (16,384 bytes).
pub fn encode_claim_attested_message(m: &ClaimAttestedMessage<'_>) -> Result<Vec<u8>, Refusal> {
    let proof_bytes = encode_storage_proof_borsh(m.proof);
    let mut out = Vec::with_capacity(1400 + m.header_rlp.len() + proof_bytes.len());
    out.push(0x00); // Message::Instruction
    out.push(0x05); // Instruction::ClaimAttested
    out.extend_from_slice(m.eth_token);
    out.extend_from_slice(&m.denom_index.to_le_bytes());
    out.extend_from_slice(&m.denom.to_le_bytes());
    out.extend_from_slice(m.root);
    out.extend_from_slice(&m.leaf_index.to_le_bytes());
    out.extend_from_slice(&(m.path.len() as u32).to_le_bytes());
    for node in m.path {
        out.extend_from_slice(node);
    }
    out.extend_from_slice(m.secret);
    out.extend_from_slice(m.cfg_id);
    out.extend_from_slice(&m.source.attest_program);
    out.extend_from_slice(&m.source.attest_instance);
    out.extend_from_slice(&m.source.deposit_root_slot.to_le_bytes());
    out.extend_from_slice(m.vault);
    out.extend_from_slice(&m.evm_chain_id.to_le_bytes());
    out.push(0x00); // Anchor::BlockHash
    out.extend_from_slice(m.anchor_block_hash);
    out.push(0x01); // header_rlp = Some(...)
    push_bytes_vec(&mut out, m.header_rlp);
    out.extend_from_slice(&proof_bytes);
    match m.recipient_opening {
        Some(op) => {
            out.push(0x01);
            out.extend_from_slice(&op);
        }
        None => out.push(0x00),
    }
    if out.len() > MAX_PRIVATE_MESSAGE_BYTES {
        return refuse(
            "message_too_large",
            format!(
                "the claim message is {} bytes, over the wallet's {}-byte private-call limit",
                out.len(),
                MAX_PRIVATE_MESSAGE_BYTES,
            ),
        );
    }
    Ok(out)
}

// ── 6. Private call (`propose_private_call`) ───────────────────────────

pub struct AttestedCallInput<'a> {
    pub bridge_program: &'a [u8; 32],
    pub token_program: &'a [u8; 32],
    pub definition: &'a [u8; 32],
    pub claimer: &'a [u8; 32],
    pub eth_token: &'a [u8; 20],
    pub denom_index: u32,
    pub denom: u128,
    pub root: &'a [u8; 32],
    pub leaf_index: u64,
    pub path: &'a [[u8; 32]],
    pub secret: &'a [u8; 32],
    pub cfg_id: &'a [u8; 32],
    pub source: &'a AttestSource,
    pub vault: &'a [u8; 20],
    pub evm_chain_id: u64,
    pub anchor_block_hash: &'a [u8; 32],
    pub header_rlp: &'a [u8],
    pub proof: &'a ParsedStorageProof,
    pub reveal_recipient: bool,
    pub sponsor_amount: u128,
    pub float: u128,
}

#[derive(Clone, Debug)]
pub struct BuiltAttestedCall {
    pub call: Value,
    pub message_bytes: usize,
    pub message_sha256: String,
    pub nullifier: [u8; 32],
    pub recipient_opening: Option<[u8; 32]>,
    pub recipient_one_time: Option<[u8; 32]>,
    pub sponsored: bool,
    pub sponsor_amount: u128,
    pub anchor_pda: [u8; 32],
    pub nullifier_pda: [u8; 32],
    pub config_pda: [u8; 32],
}

/// Builds the Names Wallet `propose_private_call` JSON for an attested claim (v8 / RFP-021).
///
/// Sponsorship applies when `!reveal_recipient && sponsor_amount > 0`; refuses with `float_empty`
/// if `float < sponsor_amount`.
pub fn build_attested_claim_call(input: &AttestedCallInput<'_>) -> Result<BuiltAttestedCall, Refusal> {
    let sponsored = !input.reveal_recipient && input.sponsor_amount > 0;
    if sponsored && input.float < input.sponsor_amount {
        return refuse(
            "float_empty",
            format!(
                "the bridge's fee float holds {}, below the sponsor amount {}; wait for it to be refilled so your private claim stays private. Nothing was proposed and your deposit stays claimable.",
                input.float, input.sponsor_amount,
            ),
        );
    }

    let opening = if input.reveal_recipient {
        None
    } else {
        Some(recipient_opening(input.secret))
    };
    let one_time = opening.map(|op| recipient_one_time(input.claimer, &op));
    let nf = nullifier(input.secret, input.claimer, input.eth_token, input.denom);
    let message = encode_claim_attested_message(&ClaimAttestedMessage {
        eth_token: input.eth_token,
        denom_index: input.denom_index,
        denom: input.denom,
        root: input.root,
        leaf_index: input.leaf_index,
        path: input.path,
        secret: input.secret,
        cfg_id: input.cfg_id,
        source: input.source,
        vault: input.vault,
        evm_chain_id: input.evm_chain_id,
        anchor_block_hash: input.anchor_block_hash,
        header_rlp: input.header_rlp,
        proof: input.proof,
        recipient_opening: opening,
    })?;
    let message_bytes = message.len();
    let message_sha256 = to_hex(&sha256(&[&message]));

    let anchor_seed = lez::attest_anchor_seed(&input.source.attest_instance, ANCHOR_KIND_BLOCK_HASH, input.anchor_block_hash);
    let nf_seed = lez::nullifier_seed(&nf);
    let anchor_pda = lez::pda(&input.source.attest_program, &anchor_seed);
    let nullifier_pda = lez::pda(input.bridge_program, &nf_seed);
    let config_pda = lez::pda(input.bridge_program, &CONFIG_SEED);

    let bridge_b58 = lez::b58(input.bridge_program);
    let tp_b58 = lez::b58(input.token_program);
    let attest_b58 = lez::b58(&input.source.attest_program);
    let def_b58 = lez::b58(input.definition);

    let mut accounts = vec![
        json!({ "seed": to_hex(&anchor_seed), "of": attest_b58, "program": attest_b58 }),
        json!({ "seed": to_hex(&nf_seed), "of": bridge_b58 }),
        json!({ "seed": to_hex(&CONFIG_SEED), "of": bridge_b58 }),
        json!({ "account": def_b58, "program": tp_b58 }),
        if input.reveal_recipient {
            json!({ "actor": "account", "program": tp_b58 })
        } else {
            json!({ "actor": "account", "program": tp_b58, "openings": true })
        },
    ];
    if sponsored {
        accounts.push(json!({ "seed": to_hex(&CONFIG_SEED), "of": bridge_b58, "program": "native" }));
        accounts.push(json!({ "actor": "account", "program": "native", "openings": true }));
    }

    let openings: Vec<String> = opening.map(|o| vec![to_hex(&o)]).unwrap_or_default();
    let fee_payer = if sponsored { "account" } else { "wallet" };
    let max_fee = if sponsored { input.sponsor_amount } else { DEFAULT_MAX_FEE };

    let call = json!({
        "programs": [bridge_b58, tp_b58, attest_b58],
        "accounts": accounts,
        "message": to_hex(&message),
        "openings": openings,
        "fee_payer": fee_payer,
        "declared": {
            "max_fee": max_fee.to_string(),
            "credits": [
                {
                    "asset": def_b58,
                    "amount": input.denom.to_string(),
                }
            ],
        },
    });

    Ok(BuiltAttestedCall {
        call,
        message_bytes,
        message_sha256,
        nullifier: nf,
        recipient_opening: opening,
        recipient_one_time: one_time,
        sponsored,
        sponsor_amount: if sponsored { input.sponsor_amount } else { 0 },
        anchor_pda,
        nullifier_pda,
        config_pda,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::eth;
    use crate::store;

    fn load_vector() -> (Value, Value, Value, Vec<Value>) {
        let vec: Value = serde_json::from_str(include_str!("../testdata/attested-claim-v1.json")).unwrap();
        let header: Value = serde_json::from_str(include_str!("../testdata/eth/attested/header.json")).unwrap();
        let proof: Value = serde_json::from_str(include_str!("../testdata/eth/attested/proof.json")).unwrap();
        let deposits: Vec<Value> = serde_json::from_str(include_str!("../testdata/eth/attested/deposits.json")).unwrap();
        (vec, header, proof, deposits)
    }

    #[test]
    fn golden_vector_matches_byte_for_byte_unsponsored_sponsored_and_reveal() {
        let (vec, header_json, proof_json, deposits_json) = load_vector();
        let inp = &vec["inputs"];
        let exp = &vec["expected"];

        let bridge = util::lez_account(inp["bridge_program"].as_str().unwrap()).unwrap();
        let token_program = util::lez_account(inp["token_program"].as_str().unwrap()).unwrap();
        let definition = util::lez_account(inp["definition"].as_str().unwrap()).unwrap();
        let attest_program = util::lez_account(inp["attest_program"].as_str().unwrap()).unwrap();
        let attest_instance = hex32(inp["attest_instance"].as_str().unwrap()).unwrap();
        let vault = eth_address(inp["vault"].as_str().unwrap()).unwrap();
        let evm_chain_id = inp["evm_chain_id"].as_u64().unwrap();
        let deposit_root_slot = inp["deposit_root_slot"].as_u64().unwrap();
        let cfg_id = hex32(inp["cfg_id"].as_str().unwrap()).unwrap();
        let eth_token = eth_address(inp["eth_token"].as_str().unwrap()).unwrap();
        let denom_index = inp["denom_index"].as_u64().unwrap() as u32;
        let denom: u128 = inp["denom"].as_str().unwrap().parse().unwrap();
        let claimer = util::lez_account(inp["claimer"].as_str().unwrap()).unwrap();
        let secret = hex32(inp["secret"].as_str().unwrap()).unwrap();
        let leaf_index = inp["leaf_index"].as_u64().unwrap();
        let anchor_block_hash = hex32(inp["anchor_block_hash"].as_str().unwrap()).unwrap();

        // 1. Header RLP
        let header_rlp = verified_header_rlp(&header_json, &anchor_block_hash).unwrap();
        assert_eq!(to_hex(&header_rlp), exp["header_rlp"].as_str().unwrap());

        // Deposits -> leaves -> path -> root
        let events: Vec<eth::DepositEvent> = deposits_json.iter().map(|l| eth::parse_deposit_log(l).unwrap()).collect();
        assert_eq!(events.len(), exp["leaves_count"].as_u64().unwrap() as usize);
        let eth_denoms: [u128; 3] = [10_000_000_000_000_000, 100_000_000_000_000_000, 1_000_000_000_000_000_000];
        let leaves: Vec<[u8; 32]> = events
            .iter()
            .map(|e| store::deposit_leaf(&cfg_id, &e.token, eth_denoms[e.denom_index as usize], &e.commitment))
            .collect();
        let idx = leaf_index as usize;
        assert_eq!(hex0x(&leaves[idx]), exp["leaf"].as_str().unwrap());
        assert_eq!(hex0x(&events[idx].commitment), exp["commitment_in_vault"].as_str().unwrap());
        let path = relayed::merkle_path(&leaves, idx);
        let path_hex: Vec<String> = path.iter().map(|p| hex0x(p)).collect();
        let exp_path: Vec<String> = exp["path"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
        assert_eq!(path_hex, exp_path);
        let root = relayed::merkle_root(&leaves[idx], leaf_index, &path);
        assert_eq!(hex0x(&root), exp["root"].as_str().unwrap());
        assert_eq!(root, events.last().unwrap().root);

        // 2. Slot
        let slot = deposit_root_slot_key(&root, deposit_root_slot);
        assert_eq!(hex0x(&slot), exp["slot"].as_str().unwrap());

        // 3. Storage proof
        let parsed_proof = parse_and_check_storage_proof(&proof_json, &vault, &slot).unwrap();

        // 4, 5, 6. Unsponsored call (matches `expected.call` exactly)
        let source = AttestSource { attest_program, attest_instance, deposit_root_slot };
        let built = build_attested_claim_call(&AttestedCallInput {
            bridge_program: &bridge,
            token_program: &token_program,
            definition: &definition,
            claimer: &claimer,
            eth_token: &eth_token,
            denom_index,
            denom,
            root: &root,
            leaf_index,
            path: &path,
            secret: &secret,
            cfg_id: &cfg_id,
            source: &source,
            vault: &vault,
            evm_chain_id,
            anchor_block_hash: &anchor_block_hash,
            header_rlp: &header_rlp,
            proof: &parsed_proof,
            reveal_recipient: false,
            sponsor_amount: 0,
            float: 0,
        })
        .unwrap();

        assert_eq!(hex0x(&built.nullifier), exp["nullifier"].as_str().unwrap());
        assert_eq!(hex0x(&built.recipient_opening.unwrap()), exp["recipient_opening"].as_str().unwrap());
        assert_eq!(lez::b58(&built.recipient_one_time.unwrap()), exp["recipient_one_time"].as_str().unwrap());
        assert_eq!(lez::b58(&built.anchor_pda), exp["anchor_pda"].as_str().unwrap());
        assert_eq!(lez::b58(&built.nullifier_pda), exp["nullifier_pda"].as_str().unwrap());
        assert_eq!(lez::b58(&built.config_pda), exp["config_pda"].as_str().unwrap());
        assert_eq!(built.message_bytes, exp["message_len"].as_u64().unwrap() as usize);
        assert_eq!(built.message_sha256, exp["message_sha256"].as_str().unwrap());
        assert_eq!(built.call["message"], exp["call"]["message"]);
        assert_eq!(built.call, exp["call"]);
        assert!(!built.sponsored);

        // Sponsored call (matches `expected.call_sponsored` exactly)
        let sponsor_amount: u128 = inp["sponsor_amount_for_call_sponsored"].as_str().unwrap().parse().unwrap();
        let built_sp = build_attested_claim_call(&AttestedCallInput {
            bridge_program: &bridge,
            token_program: &token_program,
            definition: &definition,
            claimer: &claimer,
            eth_token: &eth_token,
            denom_index,
            denom,
            root: &root,
            leaf_index,
            path: &path,
            secret: &secret,
            cfg_id: &cfg_id,
            source: &source,
            vault: &vault,
            evm_chain_id,
            anchor_block_hash: &anchor_block_hash,
            header_rlp: &header_rlp,
            proof: &parsed_proof,
            reveal_recipient: false,
            sponsor_amount,
            float: sponsor_amount,
        })
        .unwrap();
        assert!(built_sp.sponsored);
        assert_eq!(built_sp.sponsor_amount, sponsor_amount);
        assert_eq!(lez::b58(&built_sp.recipient_one_time.unwrap()), exp["recipient_one_time"].as_str().unwrap());
        assert_eq!(built_sp.call, exp["call_sponsored"]);

        // Reveal-recipient: no opening, no `openings` key on last account, wallet pays even if sponsor_amount > 0
        let built_rev = build_attested_claim_call(&AttestedCallInput {
            bridge_program: &bridge,
            token_program: &token_program,
            definition: &definition,
            claimer: &claimer,
            eth_token: &eth_token,
            denom_index,
            denom,
            root: &root,
            leaf_index,
            path: &path,
            secret: &secret,
            cfg_id: &cfg_id,
            source: &source,
            vault: &vault,
            evm_chain_id,
            anchor_block_hash: &anchor_block_hash,
            header_rlp: &header_rlp,
            proof: &parsed_proof,
            reveal_recipient: true,
            sponsor_amount,
            float: 0, // ignored when reveal_recipient = true (never sponsored)
        })
        .unwrap();
        assert!(!built_rev.sponsored);
        assert_eq!(built_rev.recipient_opening, None);
        assert_eq!(built_rev.recipient_one_time, None);
        assert_eq!(built_rev.call["openings"], json!([]));
        assert_eq!(built_rev.call["fee_payer"], "wallet");
        assert_eq!(built_rev.call["declared"]["max_fee"], DEFAULT_MAX_FEE.to_string());
        assert_eq!(built_rev.call["accounts"].as_array().unwrap().len(), 5);
        assert!(built_rev.call["accounts"][4].get("openings").is_none());
        assert_eq!(built_rev.message_bytes, built.message_bytes - 32);
        assert!(built_rev.call["message"].as_str().unwrap().ends_with("00"));
    }

    #[test]
    fn recipient_one_time_matches_golden_vector() {
        let vec: Value = serde_json::from_str(include_str!("../testdata/attested-claim-v1.json")).unwrap();
        let claimer = util::lez_account(vec["inputs"]["claimer"].as_str().unwrap()).unwrap();
        let opening = hex32(vec["expected"]["recipient_opening"].as_str().unwrap()).unwrap();
        let expected = vec["expected"]["recipient_one_time"].as_str().unwrap();

        let got = recipient_one_time(&claimer, &opening);
        assert_eq!(lez::b58(&got), expected);

        let mut other_claimer = claimer;
        other_claimer[0] ^= 0x01;
        assert_ne!(recipient_one_time(&other_claimer, &opening), got);

        let mut other_opening = opening;
        other_opening[0] ^= 0x01;
        assert_ne!(recipient_one_time(&claimer, &other_opening), got);
    }

    #[test]
    fn refusals_on_tampered_header_proof_float_size_and_config() {
        let (vec, header_json, proof_json, deposits_json) = load_vector();
        let inp = &vec["inputs"];
        let exp = &vec["expected"];
        let anchor_block_hash = hex32(inp["anchor_block_hash"].as_str().unwrap()).unwrap();
        let vault = eth_address(inp["vault"].as_str().unwrap()).unwrap();
        let slot = hex32(exp["slot"].as_str().unwrap()).unwrap();

        // 1. Header with one field changed -> hash mismatch refusal.
        let mut bad_header = header_json.clone();
        bad_header["result"]["gasUsed"] = json!("0x423d1d7");
        let err = verified_header_rlp(&bad_header, &anchor_block_hash).unwrap_err();
        assert_eq!(err.code, "proof_invalid");
        assert!(err.message.contains("hashes to"), "{err:?}");

        // 2. Proof for another address -> refused.
        let mut wrong_addr = proof_json.clone();
        wrong_addr["result"]["address"] = json!("0x0000000000000000000000000000000000000001");
        let err = parse_and_check_storage_proof(&wrong_addr, &vault, &slot).unwrap_err();
        assert_eq!(err.code, "proof_invalid");
        assert!(err.message.contains("not the bridge vault"), "{err:?}");

        // 3. Proof for another slot -> refused.
        let mut wrong_slot = proof_json.clone();
        wrong_slot["result"]["storageProof"][0]["key"] = json!("0x1111111111111111111111111111111111111111111111111111111111111111");
        let err = parse_and_check_storage_proof(&wrong_slot, &vault, &slot).unwrap_err();
        assert_eq!(err.code, "proof_invalid");
        assert!(err.message.contains("slot"), "{err:?}");

        // 4. Proof with value 0 -> refused.
        let mut zero_val = proof_json.clone();
        zero_val["result"]["storageProof"][0]["value"] = json!("0x0");
        let err = parse_and_check_storage_proof(&zero_val, &vault, &slot).unwrap_err();
        assert_eq!(err.code, "proof_invalid");
        assert!(err.message.contains("expected 1"), "{err:?}");

        // Prepare valid inputs for float and message-size checks.
        let header_rlp = verified_header_rlp(&header_json, &anchor_block_hash).unwrap();
        let parsed_proof = parse_and_check_storage_proof(&proof_json, &vault, &slot).unwrap();
        let events: Vec<eth::DepositEvent> = deposits_json.iter().map(|l| eth::parse_deposit_log(l).unwrap()).collect();
        let cfg_id = hex32(inp["cfg_id"].as_str().unwrap()).unwrap();
        let eth_denoms: [u128; 3] = [10_000_000_000_000_000, 100_000_000_000_000_000, 1_000_000_000_000_000_000];
        let leaves: Vec<[u8; 32]> = events
            .iter()
            .map(|e| store::deposit_leaf(&cfg_id, &e.token, eth_denoms[e.denom_index as usize], &e.commitment))
            .collect();
        let leaf_index = inp["leaf_index"].as_u64().unwrap();
        let path = relayed::merkle_path(&leaves, leaf_index as usize);
        let root = relayed::merkle_root(&leaves[leaf_index as usize], leaf_index, &path);
        let bridge = util::lez_account(inp["bridge_program"].as_str().unwrap()).unwrap();
        let token_program = util::lez_account(inp["token_program"].as_str().unwrap()).unwrap();
        let definition = util::lez_account(inp["definition"].as_str().unwrap()).unwrap();
        let claimer = util::lez_account(inp["claimer"].as_str().unwrap()).unwrap();
        let secret = hex32(inp["secret"].as_str().unwrap()).unwrap();
        let eth_token = eth_address(inp["eth_token"].as_str().unwrap()).unwrap();
        let denom_index = inp["denom_index"].as_u64().unwrap() as u32;
        let denom: u128 = inp["denom"].as_str().unwrap().parse().unwrap();
        let source = AttestSource {
            attest_program: util::lez_account(inp["attest_program"].as_str().unwrap()).unwrap(),
            attest_instance: hex32(inp["attest_instance"].as_str().unwrap()).unwrap(),
            deposit_root_slot: inp["deposit_root_slot"].as_u64().unwrap(),
        };

        // 5. Sponsored claim with float below sponsor amount -> float_empty.
        let err = build_attested_claim_call(&AttestedCallInput {
            bridge_program: &bridge,
            token_program: &token_program,
            definition: &definition,
            claimer: &claimer,
            eth_token: &eth_token,
            denom_index,
            denom,
            root: &root,
            leaf_index,
            path: &path,
            secret: &secret,
            cfg_id: &cfg_id,
            source: &source,
            vault: &vault,
            evm_chain_id: 11_155_111,
            anchor_block_hash: &anchor_block_hash,
            header_rlp: &header_rlp,
            proof: &parsed_proof,
            reveal_recipient: false,
            sponsor_amount: 1_500_000,
            float: 1_499_999,
        })
        .unwrap_err();
        assert_eq!(err.code, "float_empty");
        assert!(err.message.contains("float"), "{err:?}");

        // 6. Message over 16384 bytes -> refused.
        let mut oversized_proof = parsed_proof.clone();
        oversized_proof.storage_nodes.push(vec![0xaa; MAX_PRIVATE_MESSAGE_BYTES]);
        let err = build_attested_claim_call(&AttestedCallInput {
            bridge_program: &bridge,
            token_program: &token_program,
            definition: &definition,
            claimer: &claimer,
            eth_token: &eth_token,
            denom_index,
            denom,
            root: &root,
            leaf_index,
            path: &path,
            secret: &secret,
            cfg_id: &cfg_id,
            source: &source,
            vault: &vault,
            evm_chain_id: 11_155_111,
            anchor_block_hash: &anchor_block_hash,
            header_rlp: &header_rlp,
            proof: &oversized_proof,
            reveal_recipient: false,
            sponsor_amount: 0,
            float: 0,
        })
        .unwrap_err();
        assert_eq!(err.code, "message_too_large");
        assert!(err.message.contains("16384"), "{err:?}");

        // 7. Config whose source or vault differs from deployment entry -> cfg_mismatch.
        let v8_dep = config::Deployment::from_json(&serde_json::from_str::<Value>(include_str!("../testdata/deployment-v8-fixture.json")).unwrap()).unwrap();
        let good_cfg = BridgeConfig {
            cfg_id: hex32(&v8_dep.cfg_id).unwrap(),
            vault: v8_dep.vault,
            evm_chain_id: v8_dep.chain_id,
            token_program: util::lez_account(&v8_dep.token_program).unwrap(),
            admin: [1; 32],
            freezer: [2; 32],
            attestor: [3; 32],
            mint_frozen: false,
            burn_frozen: false,
            tokens: vec![],
            root_source: 1,
            attest_source: Some(AttestSource {
                attest_program: util::lez_account(&v8_dep.attest_program).unwrap(),
                attest_instance: hex32(&v8_dep.attest_instance).unwrap(),
                deposit_root_slot: 83,
            }),
            sponsor_amount: 0,
            lez_chain_id: hex32(v8_dep.bridge["lez_chain_id"].as_str().unwrap()).unwrap(),
            wound_down: false,
        };
        assert!(validate_attested_config(&good_cfg, &v8_dep).is_ok());

        // Pre-fix config (zero lez_chain_id) is refused for v8.
        let mut pre_fix_cfg = good_cfg.clone();
        pre_fix_cfg.lez_chain_id = [0; 32];
        assert_eq!(validate_attested_config(&pre_fix_cfg, &v8_dep).unwrap_err().code, "cfg_mismatch");

        // Wrong lez_chain_id vs deployment entry -> wrong_chain.
        let mut bad_lez_chain = good_cfg.clone();
        bad_lez_chain.lez_chain_id[0] ^= 0xff;
        assert_eq!(validate_attested_config(&bad_lez_chain, &v8_dep).unwrap_err().code, "wrong_chain");

        // Pinned token definition mismatch -> cfg_mismatch; matching or unpinned -> Ok.
        let mut tok = TokenEntry {
            eth_token: v8_dep.tokens[0].eth_token,
            definition: util::lez_account(&v8_dep.tokens[0].definition).unwrap(),
            decimals: v8_dep.tokens[0].decimals,
            denoms: v8_dep.tokens[0].denoms.clone(),
            claimed_value: 0,
            burned_value: 0,
            registered: true,
            mint_frozen: false,
            burn_frozen: false,
        };
        assert!(check_token_definition(&tok, &v8_dep).is_ok());
        tok.definition[0] ^= 0xff;
        assert_eq!(check_token_definition(&tok, &v8_dep).unwrap_err().code, "cfg_mismatch");
        let mut unpinned_dep = v8_dep.clone();
        unpinned_dep.tokens[0].definition.clear();
        assert!(check_token_definition(&tok, &unpinned_dep).is_ok());

        // Wrong vault
        let mut bad_vault = good_cfg.clone();
        bad_vault.vault[0] ^= 0xff;
        assert_eq!(validate_attested_config(&bad_vault, &v8_dep).unwrap_err().code, "cfg_mismatch");

        // Wrong root_source (stand-in 0 instead of attested 1)
        let mut bad_src_kind = good_cfg.clone();
        bad_src_kind.root_source = 0;
        bad_src_kind.attest_source = None;
        assert_eq!(validate_attested_config(&bad_src_kind, &v8_dep).unwrap_err().code, "cfg_mismatch");

        // Wrong attest_program
        let mut bad_attest_prog = good_cfg.clone();
        bad_attest_prog.attest_source.as_mut().unwrap().attest_program[0] ^= 0xff;
        assert_eq!(validate_attested_config(&bad_attest_prog, &v8_dep).unwrap_err().code, "cfg_mismatch");

        // Wrong attest_instance
        let mut bad_attest_inst = good_cfg.clone();
        bad_attest_inst.attest_source.as_mut().unwrap().attest_instance[0] ^= 0xff;
        assert_eq!(validate_attested_config(&bad_attest_inst, &v8_dep).unwrap_err().code, "cfg_mismatch");
    }

    #[test]
    fn verify_proof_trie_matches_all_proof_negatives_v1_cases() {
        let negatives: Value =
            serde_json::from_str(include_str!("../testdata/eth/attested/proof-negatives-v1.json")).unwrap();
        let anchor_header: Value =
            serde_json::from_str(include_str!("../testdata/eth/attested/header.json")).unwrap();
        let parent_header: Value =
            serde_json::from_str(include_str!("../testdata/eth/attested/parent-header.json")).unwrap();

        let vault = eth_address(negatives["vault"].as_str().unwrap()).unwrap();
        let root = hex32(negatives["root"].as_str().unwrap()).unwrap();
        let deposit_root_slot = negatives["deposit_root_slot"].as_u64().unwrap();
        let slot = deposit_root_slot_key(&root, deposit_root_slot);

        let anchor_hash = hex32(anchor_header["result"]["hash"].as_str().unwrap()).unwrap();
        let parent_hash = hex32(parent_header["result"]["hash"].as_str().unwrap()).unwrap();
        assert_eq!(hex0x(&anchor_hash), negatives["headers"]["anchor"].as_str().unwrap());
        assert_eq!(hex0x(&parent_hash), negatives["headers"]["parent"].as_str().unwrap());

        let anchor_rlp = verified_header_rlp(&anchor_header, &anchor_hash).unwrap();
        let parent_rlp = verified_header_rlp(&parent_header, &parent_hash).unwrap();
        let anchor_state_root = state_root_from_header_rlp(&anchor_rlp).unwrap();
        let parent_state_root = state_root_from_header_rlp(&parent_rlp).unwrap();
        assert_eq!(hex0x(&anchor_state_root), anchor_header["result"]["stateRoot"].as_str().unwrap());
        assert_eq!(hex0x(&parent_state_root), parent_header["result"]["stateRoot"].as_str().unwrap());

        let cases = negatives["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 15);
        for c in cases {
            let name = c["name"].as_str().unwrap();
            let header_kind = c["header"].as_str().unwrap();
            let (hdr_doc, hdr_hash) = match header_kind {
                "anchor" => (&anchor_header, &anchor_hash),
                "parent" => (&parent_header, &parent_hash),
                other => panic!("unexpected header kind {other} in case {name}"),
            };
            let hdr_rlp = verified_header_rlp(hdr_doc, hdr_hash).unwrap();
            let state_root = state_root_from_header_rlp(&hdr_rlp).unwrap();
            let parsed = parse_and_check_storage_proof(&c["proof"], &vault, &slot).unwrap();
            let verdict = verify_proof_trie(&state_root, &vault, &slot, &parsed);
            let expected = c["verifier"].as_str().unwrap();
            match expected {
                "accepts" => {
                    assert!(verdict.is_ok(), "case {name} expected accepts, got {verdict:?}");
                }
                "refuses" => {
                    let err = verdict.expect_err(&format!("case {name} expected refuses, got Ok"));
                    assert_eq!(err.code, "proof_invalid", "case {name}: {err:?}");
                    let prog_err = c["verifier_error"].as_str().unwrap();
                    let msg_lower = err.message.to_lowercase();
                    if prog_err.starts_with("AccountProof:") {
                        assert!(
                            msg_lower.contains("account proof") && !msg_lower.contains("storage proof"),
                            "case {name}: expected account proof refusal (program: {prog_err}), got: {}",
                            err.message
                        );
                    } else if prog_err.starts_with("StorageProof:") {
                        assert!(
                            msg_lower.contains("storage proof") && !msg_lower.contains("account proof"),
                            "case {name}: expected storage proof refusal (program: {prog_err}), got: {}",
                            err.message
                        );
                    } else {
                        panic!("unexpected verifier_error prefix in case {name}: {prog_err}");
                    }
                }
                other => panic!("unexpected verifier verdict {other} in case {name}"),
            }
        }
    }

    #[test]
    fn verify_proof_trie_handles_embedded_child_and_edge_refusals() {
        fn rlp_list_from_encoded(items: &[Vec<u8>]) -> Vec<u8> {
            let mut payload = Vec::new();
            for it in items {
                payload.extend_from_slice(it);
            }
            let mut out = rlp_len(payload.len(), 0xc0);
            out.extend_from_slice(&payload);
            out
        }
        fn hp(is_leaf: bool, nibbles: &[u8]) -> Vec<u8> {
            let odd = nibbles.len() % 2 == 1;
            let flag = (if is_leaf { 2u8 } else { 0u8 }) | u8::from(odd);
            let mut out = Vec::with_capacity(1 + nibbles.len() / 2);
            let mut i = 0;
            if odd {
                out.push((flag << 4) | nibbles[0]);
                i = 1;
            } else {
                out.push(flag << 4);
            }
            while i < nibbles.len() {
                out.push((nibbles[i] << 4) | nibbles[i + 1]);
                i += 2;
            }
            out
        }

        // Build a storage trie with an embedded (< 32 bytes) leaf inside a branch node:
        // extension(first 62 nibbles) -> branch(nibble 62) -> embedded leaf(nibble 63, value = 0x01).
        let vault = [0xabu8; 20];
        let slot = [0xcdu8; 32];
        let s_nibs = key_nibbles(&keccak(&slot));
        let embedded_leaf = rlp_list_from_encoded(&[
            rlp_bytes(&hp(true, &s_nibs[63..64])),
            rlp_bytes(&rlp_bytes(&[1u8])),
        ]);
        assert!(embedded_leaf.len() < 32, "embedded leaf must be < 32 bytes, got {}", embedded_leaf.len());
        let mut branch_items = vec![rlp_bytes(&[]); 17];
        branch_items[s_nibs[62] as usize] = embedded_leaf;
        let branch_node = rlp_list_from_encoded(&branch_items);
        let branch_hash = keccak(&branch_node);
        let ext_node = rlp_list_from_encoded(&[
            rlp_bytes(&hp(false, &s_nibs[..62])),
            rlp_bytes(&branch_hash),
        ]);
        let storage_root = keccak(&ext_node);

        // Single-leaf account trie pointing to storage_root.
        let code_hash = [0x44u8; 32];
        let acct_rlp = rlp_list_from_encoded(&[
            rlp_bytes(&[]), // nonce = 0
            rlp_bytes(&[0x05]), // balance = 5
            rlp_bytes(&storage_root),
            rlp_bytes(&code_hash),
        ]);
        let acct_leaf = rlp_list_from_encoded(&[
            rlp_bytes(&hp(true, &key_nibbles(&keccak(&vault)))),
            rlp_bytes(&acct_rlp),
        ]);
        let state_root = keccak(&acct_leaf);

        let mut value = [0u8; 32];
        value[31] = 1;
        let mut balance = [0u8; 32];
        balance[31] = 5;
        let proof = ParsedStorageProof {
            nonce: 0,
            balance,
            storage_root,
            code_hash,
            account_nodes: vec![acct_leaf.clone()],
            value,
            storage_nodes: vec![ext_node, branch_node],
        };
        verify_proof_trie(&state_root, &vault, &slot, &proof).expect("embedded child leaf must pass");

        // Extra node left over after account leaf -> refused in account proof.
        let mut extra_acct = proof.clone();
        extra_acct.account_nodes.push(acct_leaf.clone());
        let err = verify_proof_trie(&state_root, &vault, &slot, &extra_acct).unwrap_err();
        assert!(err.message.to_lowercase().contains("account proof"), "{err:?}");

        // Exclusion proof (branch points to empty string at key nibble) -> refused in storage proof.
        let mut empty_branch_items = vec![rlp_bytes(&[]); 17];
        empty_branch_items[(s_nibs[62] as usize + 1) % 16] = rlp_bytes(&[0x11; 32]);
        let empty_branch = rlp_list_from_encoded(&empty_branch_items);
        let excl_ext = rlp_list_from_encoded(&[
            rlp_bytes(&hp(false, &s_nibs[..62])),
            rlp_bytes(&keccak(&empty_branch)),
        ]);
        let excl_sroot = keccak(&excl_ext);
        let excl_acct_rlp = rlp_list_from_encoded(&[
            rlp_bytes(&[]),
            rlp_bytes(&[0x05]),
            rlp_bytes(&excl_sroot),
            rlp_bytes(&code_hash),
        ]);
        let excl_acct_leaf = rlp_list_from_encoded(&[
            rlp_bytes(&hp(true, &key_nibbles(&keccak(&vault)))),
            rlp_bytes(&excl_acct_rlp),
        ]);
        let excl_state_root = keccak(&excl_acct_leaf);
        let excl_proof = ParsedStorageProof {
            storage_root: excl_sroot,
            account_nodes: vec![excl_acct_leaf],
            storage_nodes: vec![excl_ext, empty_branch],
            ..proof.clone()
        };
        let err = verify_proof_trie(&excl_state_root, &vault, &slot, &excl_proof).unwrap_err();
        assert!(err.message.to_lowercase().contains("storage proof"), "{err:?}");

        // Path longer than 64 nibbles -> refused.
        let mut long_nibs = s_nibs.to_vec();
        long_nibs.push(0);
        let long_leaf = rlp_list_from_encoded(&[
            rlp_bytes(&hp(true, &long_nibs)),
            rlp_bytes(&rlp_bytes(&[1u8])),
        ]);
        let long_sroot = keccak(&long_leaf);
        let long_acct_rlp = rlp_list_from_encoded(&[
            rlp_bytes(&[]),
            rlp_bytes(&[0x05]),
            rlp_bytes(&long_sroot),
            rlp_bytes(&code_hash),
        ]);
        let long_acct_leaf = rlp_list_from_encoded(&[
            rlp_bytes(&hp(true, &key_nibbles(&keccak(&vault)))),
            rlp_bytes(&long_acct_rlp),
        ]);
        let long_proof = ParsedStorageProof {
            storage_root: long_sroot,
            account_nodes: vec![long_acct_leaf.clone()],
            storage_nodes: vec![long_leaf],
            ..proof
        };
        let err = verify_proof_trie(&keccak(&long_acct_leaf), &vault, &slot, &long_proof).unwrap_err();
        assert!(err.message.contains("64 nibbles"), "{err:?}");

        // Malformed header RLP -> state_root_from_header_rlp refuses.
        assert_eq!(state_root_from_header_rlp(&[0x80]).unwrap_err().code, "proof_invalid");
        assert_eq!(state_root_from_header_rlp(&[0xc0]).unwrap_err().code, "proof_invalid");
    }

    #[test]
    fn header_block_number_and_nested_result_checks() {
        let header_doc: Value = serde_json::from_str(include_str!("../testdata/eth/attested/header.json")).unwrap();
        let real_header = header_doc["result"].clone();
        let anchor_hash = hex32(real_header["hash"].as_str().unwrap()).unwrap();

        // Real Sepolia header RLP decodes block number 0xbd2745 (12,396,357) from item 8.
        let rlp = verified_header_rlp(&header_doc, &anchor_hash).unwrap();
        assert_eq!(block_number_from_header_rlp(&rlp).unwrap(), 0xbd2745);

        // Block 0 (empty byte string at item 8) and u64::MAX (8 bytes) decode cleanly.
        let mut h0 = real_header.clone();
        h0["number"] = json!("0x0");
        assert_eq!(block_number_from_header_rlp(&encode_header_rlp(&h0).unwrap()).unwrap(), 0);
        let mut hmax = real_header.clone();
        hmax["number"] = json!("0xffffffffffffffff");
        assert_eq!(block_number_from_header_rlp(&encode_header_rlp(&hmax).unwrap()).unwrap(), u64::MAX);

        // Helper to build a 15-item header RLP with a custom encoded item 8.
        let fake_header_with_num = |encoded_item8: Vec<u8>| -> Vec<u8> {
            let mut items: Vec<Vec<u8>> = (0..15).map(|_| rlp_bytes(&[])).collect();
            items[3] = rlp_bytes(&[0u8; 32]);
            items[8] = encoded_item8;
            let mut payload = Vec::new();
            for it in &items {
                payload.extend_from_slice(it);
            }
            let mut out = rlp_len(payload.len(), 0xc0);
            out.extend_from_slice(&payload);
            out
        };
        // Non-canonical leading zeros in item 8: [0x00] and [0x00, 0x01].
        assert_eq!(block_number_from_header_rlp(&fake_header_with_num(vec![0x00])).unwrap_err().code, "proof_invalid");
        assert_eq!(block_number_from_header_rlp(&fake_header_with_num(rlp_bytes(&[0x00, 0x01]))).unwrap_err().code, "proof_invalid");
        // Overflow (> 8 bytes) and list at item 8.
        assert_eq!(block_number_from_header_rlp(&fake_header_with_num(rlp_bytes(&[1u8; 9]))).unwrap_err().code, "proof_invalid");
        assert_eq!(block_number_from_header_rlp(&fake_header_with_num(vec![0xc0])).unwrap_err().code, "proof_invalid");

        // An already-unwrapped header object with a wrong `number` and a nested `result` is refused.
        let spoofed = json!({
            "number": "0x0",
            "hash": real_header["hash"],
            "result": real_header,
        });
        assert!(encode_header_rlp(&spoofed).is_err());
        assert_eq!(verified_header_rlp(&spoofed, &anchor_hash).unwrap_err().code, "proof_invalid");
        assert_eq!(verified_header_rlp_object(&spoofed, &anchor_hash).unwrap_err().code, "proof_invalid");

        // verified_header_rlp_object also refuses an un-unwrapped JSON-RPC envelope.
        assert_eq!(verified_header_rlp_object(&header_doc, &anchor_hash).unwrap_err().code, "proof_invalid");
        // While an unwrapped header object passes verified_header_rlp_object cleanly.
        assert_eq!(verified_header_rlp_object(&real_header, &anchor_hash).unwrap(), rlp);
    }
}
