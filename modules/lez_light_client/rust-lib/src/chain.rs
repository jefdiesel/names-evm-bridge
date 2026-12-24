// SPDX-License-Identifier: MIT OR Apache-2.0
//! The attestation program's accounts, read over LEZ JSON-RPC: PDA addresses, the instance config
//! (`InstanceConfig`), the store (`LcSummary`) and anchor records (`AnchorRecord`), Borsh as
//! `lez-bridge/attest/core` defines them and `lez-bridge/attest/artifacts/eth_attest-idl.json`
//! describes them. The same layouts as `lez-bridge/attest/follower/src/codec.rs` (this module's
//! build sees only its own folder, so the code is a copy), pinned by the same golden vectors: real
//! store bytes and addresses from the public demo chain (`testdata/stores.json`).

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

pub const SLOTS_PER_PERIOD: u64 = 8192;

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

/// A URL reduced to `scheme://host[:port]`: no userinfo, path or query, which is where provider
/// URLs carry API keys. For replies, records and errors.
pub fn redact(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = auth.rsplit('@').next().unwrap_or("");
    if scheme.is_empty() { "<url>".into() } else { format!("{scheme}://{host}") }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn hex0x(b: &[u8]) -> String {
    format!("0x{}", hex(b))
}

pub fn word(s: &str) -> Result<[u8; 32], String> {
    let t = s.trim().trim_start_matches("0x");
    if t.len() != 64 || !t.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("not 32 bytes of hex: {s}"));
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

pub fn account_id(s: &str) -> Result<[u8; 32], String> {
    let t = s.trim().trim_start_matches("Public/");
    bs58::decode(t).into_vec().map_err(|e| format!("{s}: {e}"))?.try_into().map_err(|_| format!("{s}: not a 32-byte account id"))
}

pub fn b58(id: &[u8; 32]) -> String {
    bs58::encode(id).into_string()
}

pub fn pda(program: &[u8; 32], seed: &[u8; 32]) -> [u8; 32] {
    sha256(&[b"/LEE/v0.2/AccountId/PDA/", &[0u8; 8], program, seed])
}
pub fn config_address(program: &[u8; 32], instance: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[b"/RFP021/attest/config/v1", instance]))
}
pub fn store_address(program: &[u8; 32], instance: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[b"/RFP021/attest/store/v1", instance]))
}
/// `kind` 1: execution block hash; 2: execution state root.
pub fn anchor_address(program: &[u8; 32], instance: &[u8; 32], kind: u8, value: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[b"/RFP021/attest/anchor/v1", instance, &[kind], value]))
}
/// `SHA256("RFP021/instance/v1" ‖ program ‖ borsh(config))`: the config's bytes on chain are its Borsh.
pub fn instance_id(program: &[u8; 32], config_bytes: &[u8]) -> [u8; 32] {
    sha256(&[b"RFP021/instance/v1", program, config_bytes])
}

struct R<'a>(&'a [u8], usize);
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.1.checked_add(n).filter(|e| *e <= self.0.len()).ok_or_else(|| format!("short at byte {}", self.1))?;
        let s = &self.0[self.1..end];
        self.1 = end;
        Ok(s)
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn w(&mut self) -> Result<[u8; 32], String> {
        Ok(self.take(32)?.try_into().unwrap())
    }
    fn opt<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<Option<T>, String> {
        match self.take(1)?[0] {
            0 => Ok(None),
            1 => f(self).map(Some),
            t => Err(format!("bad Option tag {t}")),
        }
    }
    fn end(&self) -> Result<(), String> {
        if self.1 == self.0.len() { Ok(()) } else { Err(format!("{} bytes left over", self.0.len() - self.1)) }
    }
}

/// `LcSummary`, as JSON for a reply.
pub fn store_json(b: &[u8]) -> Result<Value, String> {
    let mut r = R(b, 0);
    let instance = r.w()?;
    let chain = r.u64()?;
    let slot = r.u64()?;
    let proposer = r.u64()?;
    r.take(96)?;
    let beacon_root = r.w()?;
    let block_hash = r.w()?;
    let state_root = r.opt(|r| r.w())?;
    let block_number = r.opt(|r| r.u64())?;
    let current = r.w()?;
    let next = r.opt(|r| r.w())?;
    let updates = r.u64()?;
    r.end()?;
    Ok(json!({
        "instance": hex0x(&instance), "chain_id": chain, "slot": slot, "epoch": slot / 32, "period": slot / SLOTS_PER_PERIOD,
        "proposer_index": proposer, "beacon_root": hex0x(&beacon_root),
        "block_hash": hex0x(&block_hash), "state_root": state_root.map(|s| hex0x(&s)), "block_number": block_number,
        "current_committee": hex0x(&current), "next_committee": next.map(|n| hex0x(&n)), "updates": updates,
    }))
}

/// `InstanceConfig`, as JSON for a reply.
pub fn config_json(b: &[u8]) -> Result<Value, String> {
    let mut r = R(b, 0);
    let chain = r.u64()?;
    let gvr = r.w()?;
    let genesis_time = r.u64()?;
    let sps = r.u64()?;
    let mut forks = Vec::new();
    for _ in 0..8 {
        let epoch = r.u64()?;
        let version = r.take(4)?;
        forks.push(json!({"epoch": if epoch == u64::MAX { Value::Null } else { epoch.into() }, "version": hex0x(version)}));
    }
    let checkpoint = r.w()?;
    let min = u16::from_le_bytes(r.take(2)?.try_into().unwrap());
    let salt = r.w()?;
    r.end()?;
    let names = ["genesis", "altair", "bellatrix", "capella", "deneb", "electra", "fulu", "gloas"];
    let forks: Vec<Value> = forks.into_iter().zip(names).map(|(mut f, n)| {
        f["name"] = n.into();
        f
    }).collect();
    Ok(json!({
        "chain_id": chain, "genesis_validators_root": hex0x(&gvr), "genesis_time": genesis_time, "seconds_per_slot": sps,
        "forks": forks, "checkpoint": hex0x(&checkpoint), "min_participants": min, "salt": hex0x(&salt),
        "ws_epochs": if chain == 1 { 3532 } else { 1348 },
    }))
}

/// `AnchorRecord`, as JSON for a reply.
pub fn anchor_json(b: &[u8]) -> Result<Value, String> {
    let mut r = R(b, 0);
    let instance = r.w()?;
    let chain = r.u64()?;
    let kind = r.take(1)?[0];
    let value = r.w()?;
    let slot = r.u64()?;
    let root = r.w()?;
    let number = r.opt(|r| r.u64())?;
    r.end()?;
    Ok(json!({
        "instance": hex0x(&instance), "chain_id": chain, "kind": match kind { 0 => "block_hash", 1 => "state_root", _ => "unknown" },
        "value": hex0x(&value), "beacon_slot": slot, "beacon_root": hex0x(&root), "block_number": number,
    }))
}

/// LEZ, read only.
pub trait LezRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value, String>;
}

pub struct Http(pub String);

impl LezRpc for Http {
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(4)).timeout(Duration::from_secs(6)).redirects(0).user_agent("lez-light-client/0.1").build();
        let host = redact(&self.0);
        let r = agent.post(&self.0).send_json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
        let v: Value = match r {
            Ok(r) => r.into_json().map_err(|e| format!("{host}: {}", e.kind()))?,
            Err(ureq::Error::Status(429, _)) => return Err(format!("{host} is rate-limiting reads (HTTP 429): try again in a minute")),
            Err(ureq::Error::Status(code, _)) => return Err(format!("{host}: HTTP {code}")),
            Err(ureq::Error::Transport(t)) => return Err(format!("{host}: {}", t.kind())),
        };
        if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
            return Err(format!("{method}: {e}"));
        }
        Ok(v["result"].clone())
    }
}

fn bytes_of(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Array(a) => a.iter().map(|x| x.as_u64().filter(|n| *n < 256).map(|n| n as u8)).collect(),
        Value::String(s) => {
            const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
            for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
                acc = (acc << 6) | A.iter().position(|a| *a == c)? as u32;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    out.push((acc >> bits) as u8);
                    acc &= (1 << bits) - 1;
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// The state `program` keeps in `account`; `None` if there is none.
pub fn state(rpc: &dyn LezRpc, account: &[u8; 32], program: &[u8; 32]) -> Result<Option<Vec<u8>>, String> {
    let r = rpc.call("getAccount", json!([b58(account)]))?;
    let s = &r["data"]["actor_states"][b58(program)];
    if s.is_null() {
        return Ok(None);
    }
    bytes_of(s).map(Some).ok_or_else(|| "getAccount: the actor state is neither bytes nor base64".to_owned())
}
