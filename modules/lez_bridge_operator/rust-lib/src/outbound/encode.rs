//! The Logos blockchain node's block JSON -> canonical transaction bytes -> a channel's posts, checked: the
//! encoders of `lez-bridge/l1sig/tools/l1sig_ref.py` (Transfer 0x00, ChannelConfig 0x10, ChannelInscribe 0x11)
//! plus `deploy/l1sig-fetch-041.py`'s (ChannelWithdraw 0x13, ChannelTransfer 0x14), and `l1sig-fetch.py`'s
//! `extract` (the inscription must be the first op, the transaction hash must be the node's, the signature must
//! verify). Decoding the bytes, the hash, the MsgId, the signature check and the LEZ header are
//! `l1sig_core`'s (`lez-bridge/l1sig`). No wrong encoder passes unnoticed: a transaction whose bytes do not hash
//! to the node's hash is refused.

use super::abi::{bare, hex, unhex, unhex32};
use l1sig_core::{lez_header, parse_config, parse_post, tx_hash, verify, Era};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const OP_TRANSFER: u8 = 0x00;
pub const OP_CONFIG: u8 = l1sig_core::OP_CONFIG;
pub const OP_INSCRIBE: u8 = l1sig_core::OP_INSCRIBE;
pub const OP_CHANNEL_WITHDRAW: u8 = 0x13;
pub const OP_CHANNEL_TRANSFER: u8 = 0x14;

/// One post of the channel, as `l1sig-fetch.py collect` writes it (same field names; the posts files the check
/// writes and reads have this shape).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Post {
    pub lez_block_id: Option<u64>,
    #[serde(default)]
    pub lez_prev_hash: Option<String>,
    #[serde(default)]
    pub lez_block_hash: Option<String>,
    #[serde(default)]
    pub lez_hash_ok: bool,
    #[serde(default)]
    pub lez_block_len: usize,
    #[serde(default)]
    pub l1_block_id: String,
    pub l1_slot: u64,
    #[serde(default)]
    pub l1_final_when_read: bool,
    #[serde(default)]
    pub tx: String,
    #[serde(default)]
    pub tx_hash: String,
    #[serde(default)]
    pub signature: String,
    pub signer: String,
    pub parent: String,
    pub msg_id: String,
    #[serde(default)]
    pub signer_index: Option<usize>,
}

/// The era of a gate's `era()` word: zero is the 0.3.4 format (no fork digest).
pub fn era_of(word: &str) -> Result<Era, String> {
    let d = unhex32(word)?;
    Ok(if d == [0u8; 32] { Era::V034 } else { Era::Forked(d) })
}

fn field<'a>(p: &'a Value, k: &str) -> Result<&'a Value, String> {
    p.get(k).ok_or_else(|| format!("op payload has no '{k}'"))
}

fn hexf(p: &Value, k: &str) -> Result<Vec<u8>, String> {
    let v = field(p, k)?;
    let s = v.as_str().ok_or_else(|| format!("'{k}' is not a hex string"))?;
    unhex(s).map_err(|e| format!("'{k}': {e}"))
}

fn uint(v: &Value, k: &str) -> Result<u64, String> {
    match v {
        Value::Number(n) => n.as_u64().ok_or_else(|| format!("'{k}' is not an unsigned integer")),
        Value::String(s) => s
            .trim()
            .parse()
            .map_err(|_| format!("'{k}' is not an unsigned integer")),
        _ => Err(format!("'{k}' is not an unsigned integer")),
    }
}

fn count_byte(n: usize, what: &str) -> Result<u8, String> {
    u8::try_from(n).map_err(|_| format!("{n} {what}: bytes must be in range(0, 256)"))
}

fn list<'a>(p: &'a Value, k: &str) -> Result<&'a Vec<Value>, String> {
    field(p, k)?.as_array().ok_or_else(|| format!("'{k}' is not a list"))
}

fn enc_inputs(p: &Value) -> Result<Vec<u8>, String> {
    let ins = list(p, "inputs")?;
    let mut out = vec![count_byte(ins.len(), "inputs")?];
    for i in ins {
        out.extend(unhex(i.as_str().ok_or("an input is not a hex string")?)?);
    }
    Ok(out)
}

/// ChannelInscribe (0x11): `channel_id[32] || u32le(len) || inscription || parent[32] || signer[32]`.
pub fn enc_inscription(p: &Value) -> Result<Vec<u8>, String> {
    let ins = hexf(p, "inscription")?;
    let n = u32::try_from(ins.len()).map_err(|_| "inscription longer than 4 GB".to_string())?;
    let mut out = hexf(p, "channel_id")?;
    out.extend(n.to_le_bytes());
    out.extend(ins);
    out.extend(hexf(p, "parent")?);
    out.extend(hexf(p, "signer")?);
    Ok(out)
}

/// Transfer (0x00): `u8(n_in) || inputs[32]*n_in || u8(n_out) || (u64le value || pk[32])*n_out`.
pub fn enc_transfer(p: &Value) -> Result<Vec<u8>, String> {
    let mut out = enc_inputs(p)?;
    let outs = list(p, "outputs")?;
    out.push(count_byte(outs.len(), "outputs")?);
    for o in outs {
        out.extend(uint(field(o, "value")?, "value")?.to_le_bytes());
        out.extend(hexf(o, "pk")?);
    }
    Ok(out)
}

/// ChannelConfig (0x10): `channel || parent || u16le(n) || keys || u32le(timeframe) || u32le(timeout) ||
/// u16le(configuration_threshold) || u16le(transfer_threshold)`.
pub fn enc_config(p: &Value) -> Result<Vec<u8>, String> {
    let keys = list(p, "keys")?;
    let n = u16::try_from(keys.len()).map_err(|_| "more than 65535 keys".to_string())?;
    let mut out = hexf(p, "channel")?;
    out.extend(hexf(p, "parent")?);
    out.extend(n.to_le_bytes());
    for k in keys {
        out.extend(unhex(k.as_str().ok_or("a key is not a hex string")?)?);
    }
    let u32f = |k: &str| -> Result<[u8; 4], String> {
        let v = uint(field(p, k)?, k)?;
        u32::try_from(v)
            .map(u32::to_le_bytes)
            .map_err(|_| format!("'{k}' does not fit in 32 bits"))
    };
    let u16f = |k: &str| -> Result<[u8; 2], String> {
        let v = uint(field(p, k)?, k)?;
        u16::try_from(v)
            .map(u16::to_le_bytes)
            .map_err(|_| format!("'{k}' does not fit in 16 bits"))
    };
    out.extend(u32f("posting_timeframe")?);
    out.extend(u32f("posting_timeout")?);
    out.extend(u16f("configuration_threshold")?);
    out.extend(u16f("transfer_threshold")?);
    Ok(out)
}

/// ChannelWithdraw (0x13): `channel_id[32] || Inputs` (from the node's source only: no post with one seen).
pub fn enc_channel_withdraw(p: &Value) -> Result<Vec<u8>, String> {
    let mut out = hexf(p, "channel_id")?;
    out.extend(enc_inputs(p)?);
    Ok(out)
}

/// ChannelTransfer (0x14): `channel_id[32] || Inputs || Outputs` (checked on three real posts by the 041 wrapper).
pub fn enc_channel_transfer(p: &Value) -> Result<Vec<u8>, String> {
    let mut out = hexf(p, "channel_id")?;
    out.extend(enc_transfer(p)?);
    Ok(out)
}

/// The canonical transaction bytes the hash covers: `[fork digest ||] u8(op count) || (opcode || payload)...`.
pub fn encode_tx(mantle_tx: &Value, era: &Era) -> Result<Vec<u8>, String> {
    let ops = list(mantle_tx, "ops")?;
    let mut out = match era {
        Era::V034 => Vec::new(),
        Era::Forked(d) => d.to_vec(),
    };
    out.push(count_byte(ops.len(), "ops")?);
    for op in ops {
        let code = uint(field(op, "opcode")?, "opcode")?;
        let pl = field(op, "payload")?;
        let enc = match code {
            0x00 => enc_transfer(pl)?,
            0x10 => enc_config(pl)?,
            0x11 => enc_inscription(pl)?,
            0x13 => enc_channel_withdraw(pl)?,
            0x14 => enc_channel_transfer(pl)?,
            _ => return Err(format!("opcode {code} has no encoder here")),
        };
        out.push(code as u8);
        out.extend(enc);
    }
    Ok(out)
}

fn proof_sig(p: Option<&Value>) -> Option<[u8; 64]> {
    let s = p?.get("Ed25519Sig")?.as_str()?;
    unhex(s).ok()?.as_slice().try_into().ok()
}

/// The posts and config ops of `channel` in the node's block JSON, each re-encoded, hashed and checked (the
/// Python's `extract` without `--tolerant`: any transaction that fails a check stops the read).
pub fn extract(blocks: &[Value], channel: &str, era: &Era, finalized: bool) -> Result<(Vec<Post>, Vec<Value>), String> {
    let channel = bare(channel);
    let mut posts = Vec::new();
    let mut configs = Vec::new();
    for b in blocks {
        let hdr = b.get("header").ok_or("a block without a header")?;
        let id = hdr
            .get("id")
            .and_then(Value::as_str)
            .ok_or("a block header without an id")?
            .to_string();
        let slot = uint(hdr.get("slot").ok_or("a block header without a slot")?, "slot")?;
        let txs = b
            .get("transactions")
            .and_then(Value::as_array)
            .ok_or("a block without transactions")?;
        for t in txs {
            let mt = t.get("mantle_tx").ok_or("a transaction without mantle_tx")?;
            let ops = list(mt, "ops")?;
            for (k, op) in ops.iter().enumerate() {
                let code = uint(field(op, "opcode")?, "opcode")?;
                let pl = field(op, "payload")?;
                let node_hash = mt.get("hash").and_then(Value::as_str).map(bare).unwrap_or_default();
                if code == u64::from(OP_INSCRIBE)
                    && pl.get("channel_id").and_then(Value::as_str).map(bare) == Some(channel.clone())
                {
                    if k != 0 {
                        return Err(format!("L1 block {id}: the inscription is op {k}, not the first"));
                    }
                    let enc = encode_tx(mt, era)?;
                    let ins = parse_post(era, &enc).map_err(|e| format!("L1 block {id}: {e}"))?;
                    if hex(&ins.tx_hash) != node_hash {
                        return Err(format!(
                            "L1 block {id}: transaction hash differs from the node's (wrong --era?)"
                        ));
                    }
                    let proofs = t.get("ops_proofs").and_then(Value::as_array);
                    let sig = proof_sig(proofs.and_then(|p| p.first()));
                    match sig {
                        Some(sig) if verify(&ins.signer, &ins.tx_hash, &sig) => {
                            let lez = lez_header(ins.payload);
                            posts.push(Post {
                                lez_block_id: lez.map(|h| h.block_id),
                                lez_prev_hash: lez.map(|h| hex(&h.prev)),
                                lez_block_hash: lez.map(|h| hex(&h.hash)),
                                lez_hash_ok: lez.map(|h| h.hash_ok).unwrap_or(false),
                                lez_block_len: ins.payload.len(),
                                l1_block_id: id.clone(),
                                l1_slot: slot,
                                l1_final_when_read: finalized,
                                tx: hex(&enc),
                                tx_hash: hex(&ins.tx_hash),
                                signature: hex(&sig),
                                signer: hex(&ins.signer),
                                parent: hex(&ins.parent),
                                msg_id: hex(&ins.msg_id),
                                signer_index: None,
                            });
                        }
                        _ => return Err(format!("L1 block {id}: inscription signature does not verify")),
                    }
                } else if code == u64::from(OP_CONFIG)
                    && pl.get("channel").and_then(Value::as_str).map(bare) == Some(channel.clone())
                {
                    if k != 0 {
                        return Err(format!("L1 block {id}: the config op is op {k}, not the first"));
                    }
                    let enc = encode_tx(mt, era)?;
                    let cfg = parse_config(era, &enc).map_err(|e| format!("L1 block {id}: {e}"))?;
                    if hex(&tx_hash(&enc)) != node_hash {
                        return Err(format!(
                            "L1 block {id}: config transaction hash differs from the node's"
                        ));
                    }
                    configs.push(json!({
                        "l1_block_id": id, "l1_slot": slot, "l1_final_when_read": finalized,
                        "tx": hex(&enc), "tx_hash": hex(&cfg.tx_hash), "parent": hex(&cfg.parent), "id": hex(&cfg.id),
                        "keys": cfg.keys.iter().map(|k| hex(k)).collect::<Vec<_>>(),
                        "configuration_threshold": cfg.configuration_threshold,
                        "proof": t.get("ops_proofs").and_then(|p| p.get(0)).cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    Ok((posts, configs))
}

/// The Python's dedup and order of a collect's posts: by `(lez_block_id or -1, msg_id)`, the first of each
/// MsgId kept; then each post's index among the channel's accredited keys.
pub fn finish_posts(mut posts: Vec<Post>, keys: &[String]) -> Vec<Post> {
    let key = |p: &Post| {
        (
            p.lez_block_id.filter(|&x| x != 0).map_or(-1i128, i128::from),
            p.msg_id.clone(),
        )
    };
    posts.sort_by_key(key);
    let mut seen = std::collections::HashSet::new();
    posts.retain(|p| seen.insert(p.msg_id.clone()));
    for p in &mut posts {
        p.signer_index = keys.iter().position(|k| bare(k) == p.signer);
    }
    posts
}
