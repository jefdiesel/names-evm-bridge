// SPDX-License-Identifier: MIT OR Apache-2.0
//! Ethereum through the Logos module `beacon_api_module` (0.2.1, rev 5914fdbb): its `lc_request`
//! serves the four light-client routes with provider failover, and answers
//! `{ok, provider, body, attempts}` where `body` is the provider's JSON text, verbatim
//! (`{ok: false, code, error}` on failure). Nothing here reaches Ethereum any other way.
//!
//! [`ModuleBeacon`] is the engine's `Beacon` (the newest finality, and Ethereum's best-update
//! signers for a period from UpdatesByRange with count 1), and fetches the SSZ material the
//! submitter needs: the JSON encoded by [`crate::ssz`].

use lc_follower::engine::{Beacon, Fail};
use lc_follower::plan::Finality;
use serde_json::{json, Value};

/// The calls this module makes to `beacon_api_module` (a stand-in in tests).
pub trait BeaconCalls: Send + Sync {
    /// `lc_request(chain_id, endpoint, params_json, "", deadline_ms)`: the module's raw reply, or
    /// the host's error for the call itself.
    fn lc_request(&self, chain_id: u64, endpoint: &str, params_json: &str, deadline_ms: u64) -> Result<String, String>;
    /// `init_defaults()`: seeds the module's built-in providers where absent (idempotent, no
    /// network I/O). A fresh beacon_api_module has no chain at all until someone calls it.
    fn init_defaults(&self) -> Result<String, String>;
    /// `config_status()`: the chains it has, with their provider counts (no network I/O).
    fn config_status(&self) -> Result<String, String>;
}

/// A parsed `lc_request` answer.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub provider: String,
    pub body: Value,
}

/// Parses a `beacon_api_module` reply. The reply may arrive as JSON text once or twice encoded
/// (a host can serialise a `tstr` again), `body` as JSON text (the module's form) or as a JSON
/// value. `ok` false, a missing or unparsable body, or an empty reply is an error that says why.
pub fn parse_reply(reply: &str) -> Result<Reply, String> {
    let m = envelope(reply)?;
    let provider = m.get("provider").and_then(Value::as_str).unwrap_or("").to_owned();
    let body = match m.get("body") {
        Some(Value::String(s)) => serde_json::from_str(s).map_err(|e| format!("beacon_api_module body from {provider}: not JSON ({e})"))?,
        Some(Value::Null) | None => return Err(format!("beacon_api_module: no body from {provider}")),
        Some(other) => other.clone(),
    };
    Ok(Reply { provider, body })
}

/// A beacon_api_module answer `{ok: true, …}` as an object; `ok` false (`{code, error}`) or an
/// answer that is no JSON object is an error that says why.
fn envelope(reply: &str) -> Result<serde_json::Map<String, Value>, String> {
    if reply.trim().is_empty() {
        return Err("beacon_api_module answered nothing".into());
    }
    let mut v = Value::String(reply.to_owned());
    for _ in 0..3 {
        match &v {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(p) => v = p,
                Err(_) => break,
            },
            _ => break,
        }
    }
    let Value::Object(m) = &v else { return Err(format!("beacon_api_module: not a JSON object: {}", short(reply))) };
    if m.get("ok").and_then(Value::as_bool) != Some(true) {
        let code = m.get("code").and_then(Value::as_str).unwrap_or("");
        let error = m.get("error").map(|e| e.as_str().map_or_else(|| e.to_string(), str::to_owned)).unwrap_or_default();
        let sep = if code.is_empty() { "" } else { ": " };
        return Err(format!("beacon_api_module refused: {code}{sep}{}", if error.is_empty() { short(reply) } else { short(&error) }));
    }
    Ok(m.clone())
}

fn short(s: &str) -> String {
    lc_follower::sources::redact_text(s).chars().take(240).collect()
}

/// Ethereum through `beacon_api_module`.
pub struct ModuleBeacon<C: BeaconCalls> {
    pub calls: C,
    pub chain_id: u64,
    /// `deadline_ms` of each `lc_request` (the module's whole failover).
    pub deadline_ms: u64,
}

impl<C: BeaconCalls> ModuleBeacon<C> {
    /// Before the first request: `init_defaults()` (the module's contract: consumers seed it on
    /// start; it never seeds itself), then `config_status()` must show this chain with at least
    /// one enabled provider. Returns that chain's entry.
    pub fn ensure_chain(&self) -> Result<Value, Fail> {
        let init = self.calls.init_defaults().map_err(|e| Fail::new(format!("beacon_api_module init_defaults: {}", short(&e))))?;
        envelope(&init).map_err(|e| Fail::new(format!("init_defaults: {e}")))?;
        let st = self.calls.config_status().map_err(|e| Fail::new(format!("beacon_api_module config_status: {}", short(&e))))?;
        let st = envelope(&st).map_err(|e| Fail::new(format!("config_status: {e}")))?;
        let chain = st.get("chains").and_then(Value::as_array).and_then(|cs| cs.iter().find(|c| c["chainId"].as_u64() == Some(self.chain_id))).cloned();
        match chain {
            Some(c) if c["enabled"].as_u64().unwrap_or(0) > 0 => Ok(c),
            Some(_) => Err(Fail::new(format!("beacon_api_module has chain {} but no enabled provider: enable or add one (set_provider_enabled, add_provider)", self.chain_id))),
            None => Err(Fail::new(format!(
                "beacon_api_module has no configuration for chain {} even after init_defaults: add a provider for it (add_provider or set_beacon_config)",
                self.chain_id
            ))),
        }
    }

    fn request(&self, endpoint: &str, params: Value) -> Result<Reply, Fail> {
        let r = self.calls.lc_request(self.chain_id, endpoint, &params.to_string(), self.deadline_ms).map_err(|e| Fail::new(format!("beacon_api_module {endpoint}: {}", short(&e))))?;
        parse_reply(&r).map_err(|e| Fail::new(format!("{endpoint}: {e}")))
    }

    /// The newest finality update (`{version, data}`).
    pub fn finality_update_json(&self) -> Result<Value, Fail> {
        Ok(self.request("getLightClientFinalityUpdate", json!({}))?.body)
    }

    /// The best update of `period` (`{version, data}`), from UpdatesByRange with count 1.
    pub fn period_update_json(&self, period: u64) -> Result<Value, Fail> {
        let body = self.request("getLightClientUpdatesByRange", json!({"start_period": period, "count": 1}))?.body;
        crate::ssz::first_of_range(&body).cloned().map_err(|e| Fail::new(format!("period {period}: {e}")))
    }

    /// The bootstrap at a block root (`{version, data}`).
    pub fn bootstrap_json(&self, block_root: &[u8; 32]) -> Result<Value, Fail> {
        Ok(self.request("getLightClientBootstrap", json!({"block_root": format!("0x{}", lc_follower::codec::hex(block_root))}))?.body)
    }

    pub fn finality_update_ssz(&self) -> Result<Vec<u8>, Fail> {
        crate::ssz::finality_update(&self.finality_update_json()?).map_err(|e| Fail::new(format!("finality update: {e}")))
    }

    pub fn period_update_ssz(&self, period: u64) -> Result<Vec<u8>, Fail> {
        crate::ssz::update(&self.period_update_json(period)?).map_err(|e| Fail::new(format!("period {period} update: {e}")))
    }

    /// The sync committee SSZ of the bootstrap at `block_root`.
    pub fn bootstrap_committee_ssz(&self, block_root: &[u8; 32]) -> Result<Vec<u8>, Fail> {
        let b = self.bootstrap_json(block_root)?;
        let (_, d) = crate::ssz::item(&b).map_err(Fail::new)?;
        let c = d.get("current_sync_committee").ok_or_else(|| Fail::new("bootstrap: no current_sync_committee"))?;
        crate::ssz::sync_committee(c).map_err(|e| Fail::new(format!("bootstrap committee: {e}")))
    }

    /// The next sync committee SSZ that the period-`period` update carries.
    pub fn period_next_committee_ssz(&self, period: u64) -> Result<Vec<u8>, Fail> {
        let u = self.period_update_json(period)?;
        let (_, d) = crate::ssz::item(&u).map_err(Fail::new)?;
        let c = d.get("next_sync_committee").ok_or_else(|| Fail::new("period update: no next_sync_committee"))?;
        crate::ssz::sync_committee(c).map_err(|e| Fail::new(format!("period {period} next committee: {e}")))
    }
}

impl<C: BeaconCalls> Beacon for ModuleBeacon<C> {
    fn finality(&self) -> Result<Finality, Fail> {
        lc_follower::sources::finality_from_json(&self.finality_update_json()?)
    }
    fn describe(&self) -> String {
        format!("beacon_api_module (chain {})", self.chain_id)
    }
    /// Ethereum's best update for `period` (UpdatesByRange, count 1): its 1 bits. A period the API
    /// has no update for yet is `None` (unknown), as lc-handoff.sh's `signers` gives "".
    fn best_update_signers(&self, period: u64) -> Result<Option<u16>, Fail> {
        let body = self.request("getLightClientUpdatesByRange", json!({"start_period": period, "count": 1}))?.body;
        Ok(lc_follower::sources::signers_from_json(&body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers each endpoint from a table; records the calls.
    pub struct Table {
        pub answers: Vec<(&'static str, Result<String, String>)>,
        pub calls: Mutex<Vec<(String, String)>>,
    }
    impl BeaconCalls for Table {
        fn init_defaults(&self) -> Result<String, String> {
            self.calls.lock().unwrap().push(("init_defaults".into(), String::new()));
            self.answers.iter().find(|(e, _)| *e == "init_defaults").map(|(_, a)| a.clone()).unwrap_or_else(|| Ok(json!({"ok": true, "applied": false, "seeded": {}}).to_string()))
        }
        fn config_status(&self) -> Result<String, String> {
            self.answers.iter().find(|(e, _)| *e == "config_status").map(|(_, a)| a.clone()).unwrap_or_else(|| Err("no config_status in the table".into()))
        }
        fn lc_request(&self, chain_id: u64, endpoint: &str, params: &str, deadline_ms: u64) -> Result<String, String> {
            assert_eq!((chain_id, deadline_ms), (11_155_111, 20_000));
            self.calls.lock().unwrap().push((endpoint.to_owned(), params.to_owned()));
            self.answers.iter().find(|(e, _)| *e == endpoint).map(|(_, a)| a.clone()).unwrap_or_else(|| Err("no such endpoint in the table".into()))
        }
    }

    fn vector(name: &str) -> String {
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sepolia").join(name)).unwrap()
    }
    fn ok_text(body: &str) -> String {
        json!({"ok": true, "provider": "publicnode", "body": body, "attempts": []}).to_string()
    }

    #[test]
    fn a_reply_with_the_body_as_text_or_as_an_object() {
        let text = parse_reply(&ok_text(r#"{"version":"gloas","data":{"x":1}}"#)).unwrap();
        assert_eq!(text, Reply { provider: "publicnode".into(), body: json!({"version": "gloas", "data": {"x": 1}}) });
        let object = parse_reply(&json!({"ok": true, "provider": "p", "body": {"version": "gloas"}}).to_string()).unwrap();
        assert_eq!(object.body, json!({"version": "gloas"}));
        // encoded once more by a host
        let twice = serde_json::to_string(&ok_text("[1,2]")).unwrap();
        assert_eq!(parse_reply(&twice).unwrap().body, json!([1, 2]));
    }

    #[test]
    fn ok_false_a_provider_error_and_an_empty_reply_are_errors() {
        let e = parse_reply(&json!({"ok": false, "code": "all_failed", "error": "HTTP 503 from https://k.example/abc?key=SECRET"}).to_string()).unwrap_err();
        assert!(e.contains("all_failed") && e.contains("HTTP 503"), "{e}");
        assert!(!e.contains("SECRET"), "a provider URL's key is never repeated: {e}");
        assert!(parse_reply(&json!({"ok": false, "state": "unready", "code": "unready"}).to_string()).unwrap_err().contains("unready"));
        assert!(parse_reply("").is_err());
        assert!(parse_reply("not json").is_err());
        assert!(parse_reply(&json!({"ok": true, "provider": "p"}).to_string()).unwrap_err().contains("no body"));
        assert!(parse_reply(&json!({"ok": true, "provider": "p", "body": "<html>"}).to_string()).unwrap_err().contains("not JSON"));
    }

    fn beacon(answers: Vec<(&'static str, Result<String, String>)>) -> ModuleBeacon<Table> {
        ModuleBeacon { calls: Table { answers, calls: Mutex::new(Vec::new()) }, chain_id: 11_155_111, deadline_ms: 20_000 }
    }

    #[test]
    fn the_engine_reads_finality_and_signers_through_the_module() {
        let b = beacon(vec![
            ("getLightClientFinalityUpdate", Ok(ok_text(&vector("finality_update.json")))),
            ("getLightClientUpdatesByRange", Ok(ok_text(&vector("updates_1447.json")))),
        ]);
        let f = b.finality().unwrap();
        assert_eq!((f.signature_slot, f.finalized_slot), (11_861_394, 11_861_312));
        assert_eq!(b.best_update_signers(1447).unwrap(), Some(478));
        let calls = b.calls.calls.lock().unwrap().clone();
        assert_eq!(calls[1].0, "getLightClientUpdatesByRange");
        assert_eq!(serde_json::from_str::<Value>(&calls[1].1).unwrap(), json!({"start_period": 1447, "count": 1}));
        // no update for a period yet: unknown, not an error
        let b = beacon(vec![("getLightClientUpdatesByRange", Ok(ok_text("[]")))]);
        assert_eq!(b.best_update_signers(1448).unwrap(), None);
        // the host failing the call is a failed read
        let b = beacon(vec![("getLightClientFinalityUpdate", Err("timed out after 20000ms".into()))]);
        assert!(b.finality().unwrap_err().what.contains("timed out"));
    }

    #[test]
    fn the_submitter_gets_ssz_through_the_module() {
        let b = beacon(vec![
            ("getLightClientFinalityUpdate", Ok(ok_text(&vector("finality_update.json")))),
            ("getLightClientUpdatesByRange", Ok(ok_text(&vector("updates_1446.json")))),
            ("getLightClientBootstrap", Ok(ok_text(&vector("bootstrap.json")))),
        ]);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/sepolia");
        assert_eq!(b.finality_update_ssz().unwrap(), std::fs::read(dir.join("finality_update.ssz")).unwrap());
        assert_eq!(b.period_update_ssz(1446).unwrap().len(), 26_424);
        let root = [7u8; 32];
        let c = b.bootstrap_committee_ssz(&root).unwrap();
        assert_eq!(&std::fs::read(dir.join("bootstrap.ssz")).unwrap()[496..496 + 24_624], &c[..]);
        let calls = b.calls.calls.lock().unwrap().clone();
        assert_eq!(serde_json::from_str::<Value>(&calls.last().unwrap().1).unwrap(), json!({"block_root": format!("0x{}", "07".repeat(32))}));
    }

    #[test]
    fn the_chain_is_seeded_and_checked_before_the_first_request() {
        let status = |chains: Value| Ok(json!({"ok": true, "state": "configured", "chains": chains}).to_string());
        // a fresh module: init_defaults seeds Sepolia, config_status shows it
        let b = beacon(vec![
            ("init_defaults", Ok(json!({"ok": true, "applied": true, "seeded": {"11155111": ["lodestar", "nimbus-unstable"]}}).to_string())),
            ("config_status", status(json!([{"chainId": 1, "enabled": 3}, {"chainId": 11_155_111, "network": "sepolia", "providers": 2, "enabled": 2}]))),
        ]);
        assert_eq!(b.ensure_chain().unwrap()["enabled"], 2);
        assert_eq!(b.calls.calls.lock().unwrap()[0].0, "init_defaults", "seeded first");
        // the chain is not there (what a fresh module answers before init_defaults)
        let b = beacon(vec![("config_status", status(json!([{"chainId": 1, "enabled": 3}])))]);
        let e = b.ensure_chain().unwrap_err().what;
        assert!(e.contains("no configuration for chain 11155111") && e.contains("add_provider"), "{e}");
        // there, every provider disabled
        let b = beacon(vec![("config_status", status(json!([{"chainId": 11_155_111, "providers": 2, "enabled": 0}])))]);
        assert!(b.ensure_chain().unwrap_err().what.contains("no enabled provider"));
        // the module not ready, or the call failing
        let b = beacon(vec![("init_defaults", Ok(json!({"ok": false, "code": "unready", "error": "context not ready"}).to_string()))]);
        assert!(b.ensure_chain().unwrap_err().what.contains("unready"));
        let b = beacon(vec![("init_defaults", Err("timed out after 20000ms".into()))]);
        assert!(b.ensure_chain().unwrap_err().what.contains("timed out"));
    }
}
