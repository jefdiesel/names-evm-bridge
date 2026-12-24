//! The LEZ network profile (`networks/<name>.json`, `--network FILE` / `LEZ_BRIDGE_NETWORK`): which
//! LEZ protocol a chain speaks, where its sequencer is, its Bedrock channel id and its signing zone.
//!
//! - `lez_protocol` must equal [`LEZ_PROTOCOL`], the LEZ tag this binary links: the wallet, the
//!   message encodings and the privacy circuit are compiled in, so another LEZ version is a rebuild
//!   (one tag in the Cargo files, `VERSIONS.toml`, `networks/lez-protocols.json`), never a setting.
//! - `lez_rpc` is the chain's published endpoint (the module, the page, the forwarder read it);
//!   `lez_rpc_forward` (optional) is the loopback address `deploy/lez-loopback-forward.py` serves it
//!   on. The CLI's sequencer, when `--sequencer` is not given, is `lez_rpc_forward`, else `lez_rpc`;
//!   it still passes `allowed_sequencer` (loopback or the one demo chain), unchanged.
//! - `channel_id` (the vault's `lezChainId`): when set, the chain's own (from its `sequencer_stake`
//!   config) must equal it, or nothing is sent.
//! - `lez_zone_id` (LEZ v0.4.1's signature domain, `getZoneId`; NOT the bridge's root-source
//!   `zoneId`): when set, the wallet signs for it and the sequencer's must equal it; when empty the
//!   sequencer's is used and printed by `network-check`.
//!
//! SPDX-License-Identifier: MIT OR Apache-2.0

use anyhow::{Context as _, Result, anyhow, bail};
use sha2::{Digest as _, Sha256};

/// The LEZ release this binary is built against: the tag of its LEZ dependencies (`build.rs`; moved
/// together by `scripts/set-lez-version.sh`, checked by `scripts/check-versions.mjs` against
/// `VERSIONS.toml` `lez_build`). A key of `networks/lez-protocols.json`.
pub const LEZ_PROTOCOL: &str = env!("LEZ_PROTOCOL");

/// Whether this build's LEZ binds signatures to a zone (v0.4.1 on; `build.rs` cfg `lez_zone`).
pub const SIGNS_ZONE: bool = cfg!(lez_zone);

/// The 32-byte value each signer of a public transaction signs: from LEZ v0.4.1 bound to `zone`,
/// before it without one (`zone` is then ignored).
#[cfg(lez_zone)]
pub fn mwk(m: &lee::public_transaction::Message, zone: &[u8; 32], next: &[lee_core::signing_key::SigningKeyState]) -> [u8; 32] {
    m.message_with_keys(zone, next)
}
/// The 32-byte value each signer of a public transaction signs: from LEZ v0.4.1 bound to `zone`,
/// before it without one (`zone` is then ignored).
#[cfg(not(lez_zone))]
pub fn mwk(m: &lee::public_transaction::Message, _zone: &[u8; 32], next: &[lee_core::signing_key::SigningKeyState]) -> [u8; 32] {
    m.message_with_keys(next)
}

/// `WitnessSet::sign` of the build's LEZ (zone-bound from v0.4.1).
#[cfg(lez_zone)]
pub fn sign_witness(m: &lee::public_transaction::Message, zone: &[u8; 32], signers: &[lee::signature::Signer]) -> lee::public_transaction::WitnessSet {
    lee::public_transaction::WitnessSet::sign(m, zone, signers)
}
/// `WitnessSet::sign` of the build's LEZ (zone-bound from v0.4.1).
#[cfg(not(lez_zone))]
pub fn sign_witness(m: &lee::public_transaction::Message, _zone: &[u8; 32], signers: &[lee::signature::Signer]) -> lee::public_transaction::WitnessSet {
    lee::public_transaction::WitnessSet::sign(m, signers)
}

/// `chain_state::apply::genesis_zone` (LEZ v0.4.1, `lez/chain_state/src/apply.rs`).
pub const GENESIS_ZONE_DOMAIN: &[u8] = b"/LEZ/v0.4/GenesisZone";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub lez_protocol: String,
    pub lez_rpc: Option<String>,
    pub lez_rpc_forward: Option<String>,
    pub channel_id: Option<[u8; 32]>,
    pub lez_zone_id: Option<[u8; 32]>,
}

fn opt32(v: &serde_json::Value, key: &str) -> Result<Option<[u8; 32]>> {
    match v.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(serde_json::Value::String(s)) => {
            let t = s.trim().trim_start_matches("0x");
            if t.len() != 64 {
                bail!("{key}: expected 32 bytes of hex, got {s:?}");
            }
            let mut out = [0u8; 32];
            for (i, b) in out.iter_mut().enumerate() {
                *b = u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|e| anyhow!("{key}: {e}"))?;
            }
            Ok(Some(out))
        }
        Some(other) => bail!("{key}: expected a hex string, got {other}"),
    }
}

impl Profile {
    pub fn parse(text: &str) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_str(text).context("the network profile is not JSON")?;
        let lez_protocol = v["lez_protocol"].as_str().unwrap_or_default().trim().to_owned();
        if lez_protocol.is_empty() {
            bail!("the profile names no LEZ release yet (lez_protocol is empty): fill it, and its other values, from what the network publishes");
        }
        Ok(Self {
            name: v["name"].as_str().unwrap_or_default().to_owned(),
            lez_protocol,
            lez_rpc: v["lez_rpc"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned),
            lez_rpc_forward: v["lez_rpc_forward"].as_str().filter(|s| !s.trim().is_empty()).map(str::to_owned),
            channel_id: opt32(&v, "channel_id")?,
            lez_zone_id: opt32(&v, "lez_zone_id")?,
        })
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading the network profile {}", path.display()))?;
        let p = Self::parse(&text).with_context(|| format!("network profile {}", path.display()))?;
        p.check_protocol()?;
        Ok(p)
    }

    /// The sequencer this CLI talks to: the loopback forwarder if the profile names one, else `lez_rpc`.
    pub fn cli_rpc(&self) -> Option<String> {
        self.lez_rpc_forward.clone().or_else(|| self.lez_rpc.clone())
    }

    /// A profile for another LEZ release is refused: this build cannot sign or decode for it.
    pub fn check_protocol(&self) -> Result<()> {
        if !SIGNS_ZONE && self.lez_zone_id.is_some() && self.lez_protocol == LEZ_PROTOCOL {
            bail!("network profile {:?}: LEZ {} signs no zone, so lez_zone_id must be empty", self.name, self.lez_protocol);
        }
        if self.lez_protocol != LEZ_PROTOCOL {
            bail!(
                "network profile {:?} is LEZ {}, this build links LEZ {LEZ_PROTOCOL}: use a lez-bridge built for {} \
                 (networks/lez-protocols.json)",
                self.name,
                self.lez_protocol,
                self.lez_protocol
            );
        }
        Ok(())
    }
}

/// `SHA256("/LEZ/v0.4/GenesisZone" | channel id | genesis block hash)`: the zone a v0.4.1 chain
/// enters at genesis.
pub fn genesis_zone(channel_id: &[u8; 32], genesis_hash: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(GENESIS_ZONE_DOMAIN);
    h.update(channel_id);
    h.update(genesis_hash);
    h.finalize().into()
}

/// What a pinned value and the chain's must satisfy: equal when pinned.
pub fn check_pin(what: &str, pinned: Option<[u8; 32]>, chain: &[u8; 32]) -> Result<()> {
    if let Some(p) = pinned
        && &p != chain
    {
        bail!(
            "the chain's {what} 0x{} is not the network profile's 0x{}: another chain or a re-genesis; nothing sent",
            crate::to_hex(chain),
            crate::to_hex(&p)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_parses_and_empty_pins_are_unset() {
        let p = Profile::parse(&format!(
            r#"{{"name":"t","lez_protocol":"{LEZ_PROTOCOL}","lez_rpc":"http://127.0.0.1:3601","channel_id":"0x0101010101010101010101010101010101010101010101010101010101010101","lez_zone_id":""}}"#
        ))
        .unwrap();
        assert_eq!(p.channel_id, Some([1; 32]));
        assert_eq!(p.lez_zone_id, None);
        assert_eq!(p.lez_rpc.as_deref(), Some("http://127.0.0.1:3601"));
        assert_eq!(p.cli_rpc(), p.lez_rpc);
        let f = Profile::parse(r#"{"lez_protocol":"v0.4.1","lez_rpc":"https://x.example/","lez_rpc_forward":"http://127.0.0.1:3601"}"#).unwrap();
        assert_eq!(f.cli_rpc().as_deref(), Some("http://127.0.0.1:3601"));
        p.check_protocol().unwrap();
    }

    #[test]
    fn another_lez_release_or_a_bad_pin_is_refused() {
        let other = if LEZ_PROTOCOL == "v0.4.1" { "v0.4.0" } else { "v0.4.1" };
        let old = Profile::parse(&format!(r#"{{"name":"old","lez_protocol":"{other}"}}"#)).unwrap();
        assert!(old.check_protocol().unwrap_err().to_string().contains(&format!("this build links LEZ {LEZ_PROTOCOL}")));
        assert!(Profile::parse(r#"{"lez_protocol":"v0.4.1","lez_zone_id":"0x12"}"#).is_err());
        assert!(Profile::parse(r#"{"name":"none"}"#).is_err());
        assert!(Profile::parse(r#"{"name":"t","lez_protocol":""}"#).unwrap_err().to_string().contains("no LEZ release yet"));
    }

    #[test]
    fn a_pin_must_match_and_an_unset_pin_takes_the_chain() {
        check_pin("zone", None, &[7; 32]).unwrap();
        check_pin("zone", Some([7; 32]), &[7; 32]).unwrap();
        assert!(check_pin("zone", Some([8; 32]), &[7; 32]).is_err());
    }

    /// The golden vector `networks/vectors/lez-v0.4.1.json` holds `genesis_zone` for a fixed channel and
    /// genesis hash, written by `tests/lez_protocol_vectors.rs` from LEZ's own crate; this copy agrees.
    #[test]
    fn the_genesis_zone_matches_the_vector_file() {
        let v: serde_json::Value = serde_json::from_str(include_str!("../../../networks/vectors/lez-v0.4.1.json")).unwrap();
        let g = &v["genesis_zone"];
        let channel = opt32(g, "channel_id").unwrap().unwrap();
        let hash = opt32(g, "genesis_hash").unwrap().unwrap();
        let want = opt32(g, "zone").unwrap().unwrap();
        assert_eq!(genesis_zone(&channel, &hash), want);
    }

}

/// Golden vectors of LEZ's own encodings, from the crates this binary links, checked against the
/// protocol table `networks/lez-protocols.json` (so the table's byte strings are the crate's) and
/// written to / compared with `networks/vectors/lez-<protocol>.json`, which the Python, JS and
/// module copies test against. `LEZ_WRITE_VECTORS=1 cargo test -p lez_bridge_cli lez_vectors`
/// rewrites the file (keeping its `genesis_zone` entry, recorded from a live chain).
#[cfg(test)]
mod lez_vectors {
    use std::collections::BTreeMap;

    use lee::{
        Authority, FeeDeclaration,
        public_transaction::Message,
        signature::{KeyScheme as _, PublicAccountSecret, Schnorr, public_account_id},
    };
    use lee_core::{
        account::{AccountId, Actor, Nonce},
        program::PdaSeed,
        signing_key::{KeyType, SigningKeyState},
    };
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};

    use super::LEZ_PROTOCOL;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn pad32(s: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        assert!(s.len() <= 32, "{s}");
        out[..s.len()].copy_from_slice(s.as_bytes());
        out
    }

    fn sha(parts: &[&[u8]]) -> [u8; 32] {
        let mut h = Sha256::new();
        for p in parts {
            h.update(p);
        }
        h.finalize().into()
    }

    fn table() -> Value {
        let t: Value = serde_json::from_str(include_str!("../../../networks/lez-protocols.json")).unwrap();
        t["protocols"][LEZ_PROTOCOL].clone()
    }

    fn vectors() -> Value {
        let t = table();
        let s = |k: &str| t[k].as_str().unwrap_or_else(|| panic!("table {LEZ_PROTOCOL}.{k}")).to_owned();

        // PDAs: LEZ's AccountId::for_public_pda against the table's prefix.
        let mut pdas = Vec::new();
        for (program, seed) in [([0x11u8; 32], [0x22u8; 32]), ([0xFDu8; 32], [0u8; 32])] {
            let id = AccountId::for_public_pda(&AccountId::new(program), &PdaSeed::new(seed));
            assert_eq!(id.value(), &sha(&[&pad32(&s("pda_prefix")), &program, &seed]), "pda_prefix");
            pdas.push(json!({ "program": hex(&program), "seed": hex(&seed), "id": hex(id.value()) }));
        }

        // Public account ids: a fixed account secret's initial key (pk, commitment) and id.
        let mut accounts = Vec::new();
        for seed in [3u8, 4] {
            let secret = PublicAccountSecret::new([seed; 32]);
            let initial = lee::signature::initial_key(&secret);
            let pk = lee::signature::signing_key::<Schnorr>(&secret, Nonce(0)).1;
            let commitment = Schnorr::commit(&pk);
            assert_eq!(commitment, initial.key_commitment, "the initial key commits to pk");
            assert_eq!(commitment, sha(&[&pad32(&s("key_commitment_prefix")), pk.value()]), "key_commitment_prefix");
            let id = public_account_id(&secret);
            let inner = sha(&[&pad32(&s("initial_key_prefix")), &commitment]);
            assert_eq!(id.value(), &sha(&[&pad32(&s("public_prefix")), &inner]), "public_prefix / initial_key_prefix");
            accounts.push(json!({ "pk": hex(pk.value()), "key_commitment": hex(&commitment), "account_id": hex(id.value()), "account_id_b58": id.to_string() }));
        }

        // A public message's signing hash under a non-zero zone (LEZ's own tests use zone 0).
        let a = AccountId::new([0x31; 32]);
        let b = AccountId::new([0x32; 32]);
        let program = AccountId::new([0x33; 32]);
        let nonces: BTreeMap<AccountId, Nonce> = [(a, Nonce(0)), (b, Nonce(5))].into_iter().collect();
        let m = Message::new(
            Actor::new(a, program),
            vec![1, 2, 3, 4],
            vec![(Actor::new(a, program), Authority::Signer)],
            nonces,
            Some(FeeDeclaration::new(b, 1000, 0, 5000)),
            Vec::new(),
        );
        let next = [
            SigningKeyState { key_type: KeyType::Schnorr, key_commitment: [1; 32] },
            SigningKeyState { key_type: KeyType::Schnorr, key_commitment: [2; 32] },
        ];
        let message = borsh::to_vec(&m).unwrap();
        let next_bytes: Vec<u8> = next.iter().flat_map(|k| borsh::to_vec(k).unwrap()).collect();
        let mut keyed = Vec::new();
        let mh = sha(&[&pad32(&s("message_prefix_public")), &message]);
        if super::SIGNS_ZONE {
            for zone in [[0u8; 32], [0x5au8; 32]] {
                let mwk = super::mwk(&m, &zone, &next);
                assert_eq!(mwk, sha(&[&pad32(&s("keyed_prefix_public")), &zone, &mh, &next_bytes]), "keyed_prefix_public");
                keyed.push(json!({ "zone": hex(&zone), "message_with_keys": hex(&mwk) }));
            }
            assert_ne!(keyed[0]["message_with_keys"], keyed[1]["message_with_keys"], "the zone is signed");
        } else {
            let mwk = super::mwk(&m, &[0; 32], &next);
            assert_eq!(mwk, sha(&[&pad32(&s("keyed_prefix_public")), &mh, &next_bytes]), "keyed_prefix_public");
            keyed.push(json!({ "zone": hex(&[0u8; 32]), "message_with_keys": hex(&mwk) }));
        }

        let circuit: Vec<u8> = lee::PRIVACY_PRESERVING_CIRCUIT_ID.iter().flat_map(|w| w.to_le_bytes()).collect();
        json!({
            "_about": "Golden vectors written by lez-bridge/cli/src/network.rs (lez_vectors) from the LEZ crates at this tag; genesis_zone recorded from a live local chain. SPDX-License-Identifier: MIT OR Apache-2.0",
            "protocol": LEZ_PROTOCOL,
            "privacy_circuit_id": hex(&circuit),
            "pda": pdas,
            "public_account": accounts,
            "keyed_public": { "message_borsh": hex(&message), "next_keys_borsh": hex(&next_bytes), "cases": keyed },
        })
    }

    #[test]
    fn lez_vectors_match_the_crates_and_the_file() {
        let path = format!("{}/../../networks/vectors/lez-{LEZ_PROTOCOL}.json", env!("CARGO_MANIFEST_DIR"));
        let path = path.as_str();
        let mut got = vectors();
        let old: Value = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        got["genesis_zone"] = old["genesis_zone"].clone();
        if std::env::var_os("LEZ_WRITE_VECTORS").is_some() {
            std::fs::write(path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
            return;
        }
        assert_eq!(got, old, "networks/vectors/lez-{LEZ_PROTOCOL}.json is stale: LEZ_WRITE_VECTORS=1 rewrites it");
        assert_eq!(table()["privacy_circuit_id"].as_str(), got["privacy_circuit_id"].as_str(), "networks/lez-protocols.json privacy_circuit_id");
    }
}

