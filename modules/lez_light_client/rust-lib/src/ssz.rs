// SPDX-License-Identifier: MIT OR Apache-2.0
//! The beacon API's light-client JSON (as `beacon_api_module.lc_request` returns it) encoded as
//! SSZ: the bytes the same API serves as `application/octet-stream`, which the CLI fetches and the
//! program decodes. The layouts are the vendored Helios decoders' (`vendor/helios-consensus-core`,
//! `types/mod.rs`), for the forks the instances use:
//! - **Gloas** (Sepolia since epoch 353,024): every container has a fixed size, so it is a plain
//!   concatenation. `LightClientHeader` = beacon header, `execution_block_hash`,
//!   `execution_branch` (11); `finality_branch` 9; the sync-committee branches 11.
//! - **Electra / Fulu** (mainnet now; Sepolia before Gloas): the header holds the execution payload
//!   header (variable: `extra_data`), so the header is variable and its containers carry offsets.
//!   `execution_branch` 4; `finality_branch` 7; the sync-committee branches 6.
//!
//! Any other `version` is an error, never a guess. Tests: `testdata/sepolia` (JSON and SSZ fetched
//! together from one beacon API) must encode byte for byte.

use serde_json::Value;

/// The SSZ layout family of a beacon API `version`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// `electra`, `fulu`.
    Electra,
    /// `gloas`.
    Gloas,
}

impl Layout {
    pub fn of(version: &str) -> Result<Self, String> {
        match version.trim().to_ascii_lowercase().as_str() {
            "electra" | "fulu" => Ok(Self::Electra),
            "gloas" => Ok(Self::Gloas),
            other => Err(format!("light-client data of fork {other:?}: only electra, fulu and gloas are encoded")),
        }
    }
    fn execution_branch(self) -> usize {
        match self {
            Self::Electra => 4,
            Self::Gloas => 11,
        }
    }
    fn committee_branch(self) -> usize {
        match self {
            Self::Electra => 6,
            Self::Gloas => 11,
        }
    }
    fn finality_branch(self) -> usize {
        match self {
            Self::Electra => 7,
            Self::Gloas => 9,
        }
    }
}

/// One field of an SSZ container: fixed-size bytes in place, or variable-size bytes behind a
/// 4-byte offset.
enum Part {
    Fixed(Vec<u8>),
    Var(Vec<u8>),
}

fn container(parts: Vec<Part>) -> Vec<u8> {
    let fixed: usize = parts.iter().map(|p| if let Part::Fixed(b) = p { b.len() } else { 4 }).sum();
    let mut head = Vec::with_capacity(fixed);
    let mut tail = Vec::new();
    for p in parts {
        match p {
            Part::Fixed(b) => head.extend(b),
            Part::Var(b) => {
                head.extend(((fixed + tail.len()) as u32).to_le_bytes());
                tail.extend(b);
            }
        }
    }
    head.extend(tail);
    head
}

fn field<'a>(v: &'a Value, name: &str) -> Result<&'a Value, String> {
    v.get(name).ok_or_else(|| format!("missing field {name}"))
}

fn bytes(v: &Value, what: &str) -> Result<Vec<u8>, String> {
    let s = v.as_str().ok_or_else(|| format!("{what}: not a hex string"))?;
    let t = s.strip_prefix("0x").ok_or_else(|| format!("{what}: no 0x prefix"))?;
    if t.len() % 2 != 0 {
        return Err(format!("{what}: odd hex length"));
    }
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).map_err(|_| format!("{what}: not hex"))).collect()
}

fn fixed(v: &Value, name: &str, len: usize) -> Result<Vec<u8>, String> {
    let b = bytes(field(v, name)?, name)?;
    if b.len() != len {
        return Err(format!("{name}: {} bytes, want {len}", b.len()));
    }
    Ok(b)
}

/// A uint64 given as decimal text (the beacon API's form) or a JSON number.
fn u64_le(v: &Value, name: &str) -> Result<Vec<u8>, String> {
    let x = field(v, name)?;
    let n = match x {
        Value::String(s) => s.parse::<u64>().map_err(|_| format!("{name}: not a uint64"))?,
        Value::Number(n) => n.as_u64().ok_or_else(|| format!("{name}: not a uint64"))?,
        _ => return Err(format!("{name}: not a uint64")),
    };
    Ok(n.to_le_bytes().to_vec())
}

/// A uint256 in decimal text, as 32 bytes little-endian.
fn u256_le(v: &Value, name: &str) -> Result<Vec<u8>, String> {
    let s = field(v, name)?.as_str().ok_or_else(|| format!("{name}: not decimal text"))?;
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err(format!("{name}: not decimal text"));
    }
    let mut out = [0u8; 32];
    for d in s.bytes() {
        // out = out * 10 + d, little-endian
        let mut carry = u32::from(d - b'0');
        for byte in &mut out {
            let x = u32::from(*byte) * 10 + carry;
            *byte = (x & 0xff) as u8;
            carry = x >> 8;
        }
        if carry != 0 {
            return Err(format!("{name}: more than 256 bits"));
        }
    }
    Ok(out.to_vec())
}

fn branch(v: &Value, name: &str, len: usize) -> Result<Vec<u8>, String> {
    let a = field(v, name)?.as_array().ok_or_else(|| format!("{name}: not a list"))?;
    if a.len() != len {
        return Err(format!("{name}: {} roots, want {len} for this fork", a.len()));
    }
    let mut out = Vec::with_capacity(32 * len);
    for (i, r) in a.iter().enumerate() {
        let b = bytes(r, &format!("{name}[{i}]"))?;
        if b.len() != 32 {
            return Err(format!("{name}[{i}]: not 32 bytes"));
        }
        out.extend(b);
    }
    Ok(out)
}

/// `BeaconBlockHeader`: 112 bytes.
pub fn beacon_header(v: &Value) -> Result<Vec<u8>, String> {
    let mut b = u64_le(v, "slot")?;
    b.extend(u64_le(v, "proposer_index")?);
    for r in ["parent_root", "state_root", "body_root"] {
        b.extend(fixed(v, r, 32)?);
    }
    Ok(b)
}

/// `ExecutionPayloadHeader` of Deneb/Electra (Electra and Fulu did not change it).
fn execution_payload_header(v: &Value) -> Result<Vec<u8>, String> {
    let extra = bytes(field(v, "extra_data")?, "extra_data")?;
    if extra.len() > 32 {
        return Err("extra_data: more than 32 bytes".into());
    }
    Ok(container(vec![
        Part::Fixed(fixed(v, "parent_hash", 32)?),
        Part::Fixed(fixed(v, "fee_recipient", 20)?),
        Part::Fixed(fixed(v, "state_root", 32)?),
        Part::Fixed(fixed(v, "receipts_root", 32)?),
        Part::Fixed(fixed(v, "logs_bloom", 256)?),
        Part::Fixed(fixed(v, "prev_randao", 32)?),
        Part::Fixed(u64_le(v, "block_number")?),
        Part::Fixed(u64_le(v, "gas_limit")?),
        Part::Fixed(u64_le(v, "gas_used")?),
        Part::Fixed(u64_le(v, "timestamp")?),
        Part::Var(extra),
        Part::Fixed(u256_le(v, "base_fee_per_gas")?),
        Part::Fixed(fixed(v, "block_hash", 32)?),
        Part::Fixed(fixed(v, "transactions_root", 32)?),
        Part::Fixed(fixed(v, "withdrawals_root", 32)?),
        Part::Fixed(u64_le(v, "blob_gas_used")?),
        Part::Fixed(u64_le(v, "excess_blob_gas")?),
    ]))
}

/// `LightClientHeader`, as the part it is in an enclosing container.
fn header(v: &Value, l: Layout) -> Result<Part, String> {
    let beacon = beacon_header(field(v, "beacon")?)?;
    Ok(match l {
        Layout::Gloas => {
            let mut b = beacon;
            b.extend(fixed(v, "execution_block_hash", 32)?);
            b.extend(branch(v, "execution_branch", l.execution_branch())?);
            Part::Fixed(b)
        }
        Layout::Electra => Part::Var(container(vec![
            Part::Fixed(beacon),
            Part::Var(execution_payload_header(field(v, "execution")?)?),
            Part::Fixed(branch(v, "execution_branch", l.execution_branch())?),
        ])),
    })
}

/// `SyncCommittee`: 512 compressed keys and the aggregate key (24,624 bytes).
pub fn sync_committee(v: &Value) -> Result<Vec<u8>, String> {
    let keys = field(v, "pubkeys")?.as_array().ok_or("pubkeys: not a list")?;
    if keys.len() != 512 {
        return Err(format!("pubkeys: {} keys, want 512", keys.len()));
    }
    let mut out = Vec::with_capacity(513 * 48);
    for (i, k) in keys.iter().enumerate() {
        let b = bytes(k, &format!("pubkeys[{i}]"))?;
        if b.len() != 48 {
            return Err(format!("pubkeys[{i}]: not 48 bytes"));
        }
        out.extend(b);
    }
    out.extend(fixed(v, "aggregate_pubkey", 48)?);
    Ok(out)
}

fn sync_aggregate(v: &Value) -> Result<Vec<u8>, String> {
    let mut b = fixed(v, "sync_committee_bits", 64)?;
    b.extend(fixed(v, "sync_committee_signature", 96)?);
    Ok(b)
}

/// `{version, data}` (one beacon API item) to its layout and `data`.
pub fn item(v: &Value) -> Result<(Layout, &Value), String> {
    let version = v.get("version").and_then(Value::as_str).ok_or("no version in the light-client data")?;
    Ok((Layout::of(version)?, field(v, "data")?))
}

/// `LightClientFinalityUpdate` from `{version, data}`.
pub fn finality_update(v: &Value) -> Result<Vec<u8>, String> {
    let (l, d) = item(v)?;
    Ok(container(vec![
        header(field(d, "attested_header")?, l)?,
        header(field(d, "finalized_header")?, l)?,
        Part::Fixed(branch(d, "finality_branch", l.finality_branch())?),
        Part::Fixed(sync_aggregate(field(d, "sync_aggregate")?)?),
        Part::Fixed(u64_le(d, "signature_slot")?),
    ]))
}

/// `LightClientUpdate` (a period update, with the next sync committee) from `{version, data}`.
pub fn update(v: &Value) -> Result<Vec<u8>, String> {
    let (l, d) = item(v)?;
    Ok(container(vec![
        header(field(d, "attested_header")?, l)?,
        Part::Fixed(sync_committee(field(d, "next_sync_committee")?)?),
        Part::Fixed(branch(d, "next_sync_committee_branch", l.committee_branch())?),
        header(field(d, "finalized_header")?, l)?,
        Part::Fixed(branch(d, "finality_branch", l.finality_branch())?),
        Part::Fixed(sync_aggregate(field(d, "sync_aggregate")?)?),
        Part::Fixed(u64_le(d, "signature_slot")?),
    ]))
}

/// `LightClientBootstrap` from `{version, data}`.
// Not used by the job (it never creates an instance: that is `Init`, whose message carries the
// bootstrap SSZ); kept and tested byte for byte for the module's own `Init` later.
#[cfg_attr(not(test), allow(dead_code))]
pub fn bootstrap(v: &Value) -> Result<Vec<u8>, String> {
    let (l, d) = item(v)?;
    Ok(container(vec![
        header(field(d, "header")?, l)?,
        Part::Fixed(sync_committee(field(d, "current_sync_committee")?)?),
        Part::Fixed(branch(d, "current_sync_committee_branch", l.committee_branch())?),
    ]))
}

/// The first update of a `getLightClientUpdatesByRange` answer (a list of `{version, data}`).
pub fn first_of_range(v: &Value) -> Result<&Value, String> {
    match v {
        Value::Array(a) => a.first().ok_or_else(|| "the beacon API served no update for this period".to_owned()),
        _ => Err("the updates answer is not a list".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    /// The vectors: each source's JSON and SSZ answers for the same items, fetched together
    /// (testdata/sepolia/SOURCE.txt): publicnode, and Lodestar (the soak follower's first API).
    fn sources() -> Vec<PathBuf> {
        let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sepolia");
        vec![d.clone(), d.join("lodestar")]
    }
    fn json(dir: &Path, name: &str) -> Value {
        serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap()
    }
    fn ssz(dir: &Path, name: &str) -> Vec<u8> {
        std::fs::read(dir.join(name)).unwrap()
    }
    /// `/light_client/updates` SSZ: `[u64 LE len][4-byte fork digest][payload]` per item (the CLI's
    /// `split_updates`).
    fn first_chunk(b: &[u8]) -> Vec<u8> {
        let n = u64::from_le_bytes(b[..8].try_into().unwrap()) as usize;
        assert_eq!(b.len(), 8 + n, "one item");
        b[12..8 + n].to_vec()
    }

    #[test]
    fn a_gloas_finality_update_encodes_byte_for_byte() {
        for d in sources() {
            assert_eq!(json(&d, "finality_update.json")["version"], "gloas");
            let b = finality_update(&json(&d, "finality_update.json")).unwrap();
            assert_eq!(b.len(), 1448);
            assert_eq!(b, ssz(&d, "finality_update.ssz"), "{}", d.display());
        }
    }

    #[test]
    fn gloas_period_updates_with_their_next_committee_encode_byte_for_byte() {
        for d in sources() {
            for p in ["1446", "1447"] {
                let j = json(&d, &format!("updates_{p}.json"));
                let b = update(first_of_range(&j).unwrap()).unwrap();
                assert_eq!(b.len(), 26_424);
                assert_eq!(b, first_chunk(&ssz(&d, &format!("updates_{p}.ssz"))), "period {p} from {}", d.display());
            }
        }
    }

    #[test]
    fn a_fulu_period_update_encodes_byte_for_byte() {
        // The Electra layout: variable headers behind offsets (an execution payload header each).
        let d = &sources()[0];
        let j = json(d, "updates_1375.json");
        assert_eq!(first_of_range(&j).unwrap()["version"], "fulu");
        assert_eq!(update(first_of_range(&j).unwrap()).unwrap(), first_chunk(&ssz(d, "updates_1375.ssz")));
    }

    #[test]
    fn a_gloas_bootstrap_and_its_committee_encode_byte_for_byte() {
        for d in sources() {
            let j = json(&d, "bootstrap.json");
            let b = bootstrap(&j).unwrap();
            assert_eq!(b, ssz(&d, "bootstrap.ssz"), "{}", d.display());
            // the committee is the bootstrap's bytes after the 496-byte Gloas header
            let c = sync_committee(&j["data"]["current_sync_committee"]).unwrap();
            assert_eq!(c.len(), 24_624);
            assert_eq!(&b[496..496 + 24_624], &c[..]);
        }
    }

    #[test]
    fn helios_decodes_what_this_encodes() {
        use helios_consensus_core::consensus_spec::MainnetConsensusSpec as S;
        use helios_consensus_core::types::{Bootstrap, FinalityUpdate, Update};
        use ssz::Decode;
        let d = &sources()[0];
        let f = FinalityUpdate::<S>::from_ssz_bytes(&finality_update(&json(d, "finality_update.json")).unwrap()).unwrap();
        assert_eq!(*f.signature_slot(), json(d, "finality_update.json")["data"]["signature_slot"].as_str().unwrap().parse::<u64>().unwrap());
        let j = json(d, "updates_1375.json");
        assert!(Update::<S>::from_ssz_bytes(&update(first_of_range(&j).unwrap()).unwrap()).is_ok());
        assert!(Bootstrap::<S>::from_ssz_bytes(&bootstrap(&json(d, "bootstrap.json")).unwrap()).is_ok());
    }

    #[test]
    fn unknown_forks_and_bad_fields_are_errors() {
        let d = &sources()[0];
        for v in ["deneb", "capella", "heze", ""] {
            let mut j = json(d, "finality_update.json");
            j["version"] = v.into();
            assert!(finality_update(&j).unwrap_err().contains("only electra, fulu and gloas"), "{v}");
        }
        let mut j = json(d, "finality_update.json");
        j.as_object_mut().unwrap().remove("version");
        assert!(finality_update(&j).is_err());
        let mut j = json(d, "finality_update.json");
        j["data"]["finality_branch"].as_array_mut().unwrap().pop();
        assert!(finality_update(&j).unwrap_err().contains("finality_branch"));
        let mut j = json(d, "finality_update.json");
        j["data"]["signature_slot"] = "-1".into();
        assert!(finality_update(&j).is_err());
        assert!(first_of_range(&serde_json::json!([])).is_err());
        assert_eq!(u256_le(&serde_json::json!({"x": "256"}), "x").unwrap()[..2], [0, 1]);
        assert!(u256_le(&serde_json::json!({"x": "1".repeat(80)}), "x").is_err());
    }
}
