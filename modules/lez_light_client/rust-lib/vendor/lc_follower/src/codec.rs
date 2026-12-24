// SPDX-License-Identifier: MIT OR Apache-2.0
//! The attestation program's accounts, read without linking the program: PDA addresses, the store
//! (`LcSummary`), the instance config (`InstanceConfig`) and a period job's state (`JobState`), all
//! Borsh as `lez-bridge/attest/core/src/lib.rs` defines them. Pinned by golden vectors: real store
//! bytes and addresses read from the public demo chain (`tests/data/stores.json`), and the IDL
//! (`lez-bridge/attest/artifacts/eth_attest-idl.json`) describes the same layouts.

use sha2::{Digest, Sha256};

pub const SLOTS_PER_PERIOD: u64 = 32 * 256;
pub const SLOTS_PER_EPOCH: u64 = 32;

const PDA_PREFIX: &[u8] = b"/LEE/v0.2/AccountId/PDA/";
const CONFIG_SEED_DOMAIN: &[u8] = b"/RFP021/attest/config/v1";
const STORE_SEED_DOMAIN: &[u8] = b"/RFP021/attest/store/v1";
const ANCHOR_SEED_DOMAIN: &[u8] = b"/RFP021/attest/anchor/v1";
const JOB_SEED_DOMAIN: &[u8] = b"/RFP021/attest/job/v1";
const JOB_TAG: &[u8] = b"RFP021/job/v1";

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Result<Vec<u8>, String> {
    let t = s.trim().trim_start_matches("0x");
    if !t.len().is_multiple_of(2) || !t.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("not hex: {s}"));
    }
    (0..t.len()).step_by(2).map(|i| u8::from_str_radix(&t[i..i + 2], 16).map_err(|e| e.to_string())).collect()
}

pub fn word(s: &str) -> Result<[u8; 32], String> {
    unhex(s)?.try_into().map_err(|_| format!("not 32 bytes: {s}"))
}

/// A LEZ account id from base58 (an optional `Public/` prefix is dropped).
pub fn account_id(s: &str) -> Result<[u8; 32], String> {
    let t = s.trim().trim_start_matches("Public/");
    bs58::decode(t).into_vec().map_err(|e| format!("{s}: {e}"))?.try_into().map_err(|_| format!("{s}: not 32 bytes"))
}

pub fn b58(id: &[u8; 32]) -> String {
    bs58::encode(id).into_string()
}

/// `SHA256(PDA_PREFIX ‖ 8 zero bytes ‖ program ‖ seed)` (as `scripts/verify-evidence.py`): LEZ
/// rc3's rule, unchanged in v0.4.1 (`lez-bridge/attest/idl` test
/// `the_pda_rule_on_lez_v0_4_1_gives_the_recorded_addresses` checks it against lee_core v0.4.1's
/// `AccountId::for_public_pda` and these same recorded addresses).
pub fn pda(program: &[u8; 32], seed: &[u8; 32]) -> [u8; 32] {
    sha256(&[PDA_PREFIX, &[0u8; 8], program, seed])
}

pub fn config_address(program: &[u8; 32], instance: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[CONFIG_SEED_DOMAIN, instance]))
}

pub fn store_address(program: &[u8; 32], instance: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[STORE_SEED_DOMAIN, instance]))
}

/// `kind` 1 = execution block hash, 2 = execution state root.
pub fn anchor_address(program: &[u8; 32], instance: &[u8; 32], kind: u8, value: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[ANCHOR_SEED_DOMAIN, instance, &[kind], value]))
}

/// `job_id(prev, update_digest)` with `prev` given as the store's Borsh bytes (the store's state
/// IS `borsh(LcSummary)`), and its PDA.
pub fn job_id(store_bytes: &[u8], update_digest: &[u8; 32]) -> [u8; 32] {
    sha256(&[JOB_TAG, store_bytes, update_digest])
}

pub fn job_address(program: &[u8; 32], job_id: &[u8; 32]) -> [u8; 32] {
    pda(program, &sha256(&[JOB_SEED_DOMAIN, job_id]))
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(n).filter(|e| *e <= self.b.len()).ok_or_else(|| format!("short at byte {}", self.at))?;
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn w32(&mut self) -> Result<[u8; 32], String> {
        Ok(self.take(32)?.try_into().unwrap())
    }
    fn option<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<Option<T>, String> {
        match self.take(1)?[0] {
            0 => Ok(None),
            1 => f(self).map(Some),
            t => Err(format!("bad Option tag {t} at byte {}", self.at - 1)),
        }
    }
    fn done(&self) -> Result<(), String> {
        if self.at == self.b.len() { Ok(()) } else { Err(format!("{} bytes left over", self.b.len() - self.at)) }
    }
}

/// The store PDA's state (`LcSummary`), the fields a follower and a reader use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    pub instance_id: [u8; 32],
    pub evm_chain_id: u64,
    pub slot: u64,
    pub proposer_index: u64,
    pub beacon_root: [u8; 32],
    pub block_hash: [u8; 32],
    pub state_root: Option<[u8; 32]>,
    pub block_number: Option<u64>,
    pub current_committee: [u8; 32],
    pub next_committee: Option<[u8; 32]>,
    pub updates: u64,
}

impl Store {
    pub fn decode(b: &[u8]) -> Result<Self, String> {
        let mut r = Reader { b, at: 0 };
        let instance_id = r.w32()?;
        let evm_chain_id = r.u64()?;
        let slot = r.u64()?;
        let proposer_index = r.u64()?;
        r.take(96)?; // parent, state and body roots of the beacon header
        let beacon_root = r.w32()?;
        let block_hash = r.w32()?;
        let state_root = r.option(|r| r.w32())?;
        let block_number = r.option(|r| r.u64())?;
        let current_committee = r.w32()?;
        let next_committee = r.option(|r| r.w32())?;
        let updates = r.u64()?;
        r.done()?;
        Ok(Self { instance_id, evm_chain_id, slot, proposer_index, beacon_root, block_hash, state_root, block_number, current_committee, next_committee, updates })
    }

    pub fn period(&self) -> u64 {
        self.slot / SLOTS_PER_PERIOD
    }
}

/// The config PDA's state (`InstanceConfig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceConfig {
    pub evm_chain_id: u64,
    pub genesis_validators_root: [u8; 32],
    pub genesis_time: u64,
    pub seconds_per_slot: u64,
    pub forks: Vec<(u64, [u8; 4])>,
    pub checkpoint: [u8; 32],
    pub min_participants: u16,
    pub salt: [u8; 32],
}

impl InstanceConfig {
    pub fn decode(b: &[u8]) -> Result<Self, String> {
        let mut r = Reader { b, at: 0 };
        let evm_chain_id = r.u64()?;
        let genesis_validators_root = r.w32()?;
        let genesis_time = r.u64()?;
        let seconds_per_slot = r.u64()?;
        let mut forks = Vec::with_capacity(8);
        for _ in 0..8 {
            let epoch = r.u64()?;
            forks.push((epoch, r.take(4)?.try_into().unwrap()));
        }
        let checkpoint = r.w32()?;
        let min_participants = r.u16()?;
        let salt = r.w32()?;
        r.done()?;
        Ok(Self { evm_chain_id, genesis_validators_root, genesis_time, seconds_per_slot, forks, checkpoint, min_participants, salt })
    }

    /// The program's weak-subjectivity bound in epochs (`eth_attest_core::ws_epochs`).
    pub fn ws_epochs(&self) -> u64 {
        if self.evm_chain_id == 1 { 3_532 } else { 1_348 }
    }

    /// `eth_attest_core::ws_deadline_ms`: no update applies at or after this LEZ block time.
    pub fn ws_deadline_ms(&self, store_slot: u64) -> Option<u64> {
        let at = store_slot.checked_add(self.ws_epochs().checked_mul(SLOTS_PER_EPOCH)?)?;
        self.genesis_time.checked_add(at.checked_mul(self.seconds_per_slot)?)?.checked_mul(1000)
    }

    /// The wall-clock time (ms) a beacon slot starts.
    pub fn slot_ms(&self, slot: u64) -> Option<u64> {
        self.genesis_time.checked_add(slot.checked_mul(self.seconds_per_slot)?)?.checked_mul(1000)
    }
}

/// A job PDA's state: `JobState::Open(PeriodJob)` (tag 0, whose first field is `prev`) or `Done`
/// (tag 1). The follower only needs whether a job is open on the store as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Absent,
    OpenOnStore,
    OpenStale,
    Done,
}

pub fn job_state(state: Option<&[u8]>, store_bytes: &[u8]) -> Job {
    match state {
        None => Job::Absent,
        Some([]) => Job::Absent,
        Some([1, ..]) => Job::Done,
        Some([0, rest @ ..]) if rest.starts_with(store_bytes) => Job::OpenOnStore,
        Some(_) => Job::OpenStale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn stores() -> Vec<Value> {
        let v: Value = serde_json::from_str(include_str!("../tests/data/stores.json")).unwrap();
        v["stores"].as_array().unwrap().clone()
    }

    #[test]
    fn store_addresses_match_the_public_chain() {
        for s in stores() {
            let p = account_id(s["program"].as_str().unwrap()).unwrap();
            let i = word(s["instance"].as_str().unwrap()).unwrap();
            assert_eq!(b58(&store_address(&p, &i)), s["store"].as_str().unwrap());
        }
    }

    #[test]
    fn real_stores_decode_to_the_last_byte() {
        let all = stores();
        let a = Store::decode(&unhex(all[0]["state_hex"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(hex(&a.instance_id), all[0]["instance"].as_str().unwrap().trim_start_matches("0x"));
        assert_eq!(a.evm_chain_id, 11_155_111);
        assert!(a.slot >= 11_600_288, "the lc-public store is at or past its recorded floor");
        assert_eq!(a.state_root, None, "Sepolia runs Gloas: no state root in the light-client header");
        assert_eq!(a.block_number, None);
        let b = Store::decode(&unhex(all[1]["state_hex"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(hex(&b.next_committee.unwrap())[..8], *"1f920a67", "the handoff store knew period 1417's committee");
        // one byte short, one byte more, a bad Option tag: refused
        let raw = unhex(all[1]["state_hex"].as_str().unwrap()).unwrap();
        assert!(Store::decode(&raw[..raw.len() - 1]).is_err());
        let mut more = raw.clone();
        more.push(0);
        assert!(Store::decode(&more).is_err());
        let mut bad = raw;
        bad[32 + 8 + 8 + 8 + 96 + 32 + 32] = 7;
        assert!(Store::decode(&bad).is_err());
    }

    /// Real accounts of the handoff-capable instance on the public demo chain (read only, 2026-11-19):
    /// the config, store and anchor PDAs this code derives are the ones holding its state, the
    /// config hashes to the instance id, and the anchor record names the store's block hash.
    #[test]
    fn real_config_and_anchor_from_the_public_chain() {
        let v: Value = serde_json::from_str(include_str!("../tests/data/instance.json")).unwrap();
        let p = account_id(v["program"].as_str().unwrap()).unwrap();
        let i = word(v["instance"].as_str().unwrap()).unwrap();
        assert_eq!(b58(&config_address(&p, &i)), v["config_pda"].as_str().unwrap());
        assert_eq!(b58(&store_address(&p, &i)), v["store_pda"].as_str().unwrap());
        let config_bytes = unhex(v["config_hex"].as_str().unwrap()).unwrap();
        assert_eq!(sha256(&[b"RFP021/instance/v1", &p, &config_bytes]), i, "the config is this instance's");
        let c = InstanceConfig::decode(&config_bytes).unwrap();
        assert_eq!((c.evm_chain_id, c.seconds_per_slot, c.genesis_time), (11_155_111, 12, 1_655_733_600));
        assert_eq!(c.forks[7].0, 353_024, "Sepolia's Gloas epoch");
        assert!(c.min_participants >= 342);
        let s = Store::decode(&unhex(v["store_hex"].as_str().unwrap()).unwrap()).unwrap();
        let bh = word(v["anchor_block_hash"].as_str().unwrap()).unwrap();
        assert_eq!(s.block_hash, bh);
        assert_eq!(b58(&anchor_address(&p, &i, 1, &bh)), v["anchor_pda"].as_str().unwrap());
        let a = unhex(v["anchor_hex"].as_str().unwrap()).unwrap();
        assert_eq!((&a[..32], a[40], &a[41..73]), (&i[..], 0u8, &bh[..]), "AnchorRecord: instance, Anchor::BlockHash (Borsh tag 0), the hash");
    }

    #[test]
    fn config_round_trip_and_ws_deadline() {
        let mut b = Vec::new();
        b.extend(11_155_111u64.to_le_bytes());
        b.extend([7u8; 32]);
        b.extend(1_655_733_600u64.to_le_bytes());
        b.extend(12u64.to_le_bytes());
        for i in 0..8u64 {
            b.extend((i * 10).to_le_bytes());
            b.extend([0x90, 0, 0, i as u8]);
        }
        b.extend([9u8; 32]);
        b.extend(342u16.to_le_bytes());
        b.extend([0u8; 32]);
        let c = InstanceConfig::decode(&b).unwrap();
        assert_eq!(c.min_participants, 342);
        assert_eq!(c.forks[7], (70, [0x90, 0, 0, 7]));
        // the program's formula: genesis + (slot + 1348 * 32) * 12 seconds
        assert_eq!(c.ws_deadline_ms(100).unwrap(), (1_655_733_600 + (100 + 1_348 * 32) * 12) * 1000);
        assert!(InstanceConfig::decode(&b[..b.len() - 1]).is_err());
    }

    #[test]
    fn job_states() {
        let store = [5u8; 10];
        assert_eq!(job_state(None, &store), Job::Absent);
        let mut open = vec![0u8];
        open.extend(store);
        open.extend([1, 2, 3]);
        assert_eq!(job_state(Some(&open), &store), Job::OpenOnStore);
        open[3] = 9;
        assert_eq!(job_state(Some(&open), &store), Job::OpenStale);
        assert_eq!(job_state(Some(&[1]), &store), Job::Done);
    }
}
