// SPDX-License-Identifier: MIT OR Apache-2.0
//! Where the follower reads from.
//!
//! - Ethereum consensus, two implementations of [`Beacon`]:
//!   - [`LogosBeacon`]: the Logos Ethereum core modules through Logos Core (`logosctl call
//!     beacon_api_module lc_request <chain> getLightClientFinalityUpdate {} "" 0`;
//!     `logos-co/logos-evm-beacon-api-module` 0.2.0 at `aca138e`, read 2026-11-19). The default when
//!     it answers. It returns the provider's JSON, which is all the follower's decisions need. The
//!     update SSZ the program takes is still fetched by the CLI from a beacon API: that module serves
//!     JSON only (`Accept: application/json`, `rust-lib/src/beacon.rs`) [ext].
//!   - [`HttpBeacon`]: a beacon API directly (a list, tried in order).
//! - Ethereum execution: the chain id the instance is for, checked at start, through
//!   `eth_rpc_module`'s `raw_rpc` or an execution JSON-RPC directly.
//! - LEZ: JSON-RPC `getAccount`, `getAccountBalance` (no wallet needed to read).

use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::engine::{Beacon, Chain, Fail};
use crate::plan::Finality;

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(20)).user_agent("lc-follower/0.1").build()
}

/// A URL reduced to `scheme://host[:port]`: no userinfo, path or query, where provider URLs carry
/// API keys. Every URL the follower logs, puts in its status or in an error goes through this.
pub fn redact(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = auth.rsplit('@').next().unwrap_or("");
    if scheme.is_empty() { "<url>".into() } else { format!("{scheme}://{host}") }
}

/// Every `http(s)://…` in a text (e.g. a CLI's error line), redacted.
pub fn redact_text(text: &str) -> String {
    text.split(' ').map(|w| if let Some(i) = w.find("http") { if w[i..].starts_with("http://") || w[i..].starts_with("https://") { format!("{}{}", &w[..i], redact(w[i..].trim_end_matches([')', ',', '.', ';', '"', '\'']))) } else { w.to_owned() } } else { w.to_owned() }).collect::<Vec<_>>().join(" ")
}

/// Whether a URL can go on a command line: no userinfo, no query, no path beyond `/`.
pub fn plain(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (auth, path) = rest.split_once('/').unwrap_or((rest, ""));
    !auth.contains('@') && !url.contains('?') && !url.contains('#') && path.is_empty()
}

fn http_fail(url: &str, e: ureq::Error) -> Fail {
    let host = redact(url);
    match e {
        ureq::Error::Status(code, r) => {
            let retry = r.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
            Fail { what: format!("{host}: HTTP {code}"), retry_after_s: if code == 429 { Some(retry.unwrap_or(60)) } else { retry } }
        }
        // ureq's Display of a transport error can carry the full URL: only its kind is kept
        ureq::Error::Transport(t) => Fail::new(format!("{host}: {}", t.kind())),
    }
}

fn num(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// The two slots from a finality update in the beacon API's JSON (`{version, data: {...}}` or the
/// bare `data` object).
pub fn finality_from_json(v: &Value) -> Result<Finality, Fail> {
    let d = if v.get("data").is_some() { &v["data"] } else { v };
    let sig = num(&d["signature_slot"]);
    let fin = num(&d["finalized_header"]["beacon"]["slot"]);
    match (sig, fin) {
        (Some(signature_slot), Some(finalized_slot)) => Ok(Finality { signature_slot, finalized_slot }),
        _ => Err(Fail::new("the finality update has no signature_slot or finalized_header.beacon.slot")),
    }
}

/// The signers of a light-client update in the beacon API's JSON (`/light_client/updates` gives a
/// list of `{version, data}`; a bare object or `data` is taken too): the 1 bits of
/// `sync_aggregate.sync_committee_bits` (lc-handoff.sh `signers`).
pub fn signers_from_json(v: &Value) -> Option<u16> {
    let d = match v {
        Value::Array(a) => a.first()?,
        other => other,
    };
    let d = d.get("data").unwrap_or(d);
    let bits = crate::codec::unhex(d["sync_aggregate"]["sync_committee_bits"].as_str()?).ok()?;
    Some(bits.iter().map(|b| b.count_ones() as u16).sum())
}

pub struct HttpBeacon {
    pub urls: Vec<String>,
}

impl HttpBeacon {
    fn get(&self, path: &str) -> Result<Value, Fail> {
        let mut last = Fail::new("no beacon URL configured");
        for base in &self.urls {
            let url = format!("{}{path}", base.trim_end_matches('/'));
            match agent().get(&url).set("Accept", "application/json").call() {
                Ok(r) => match r.into_json::<Value>() {
                    Ok(v) => return Ok(v),
                    Err(e) => last = Fail::new(format!("{}: {}", redact(&url), e.kind())),
                },
                Err(e) => last = http_fail(&url, e),
            }
        }
        Err(last)
    }
}

impl Beacon for HttpBeacon {
    fn finality(&self) -> Result<Finality, Fail> {
        finality_from_json(&self.get("/eth/v1/beacon/light_client/finality_update")?)
    }
    fn describe(&self) -> String {
        format!("beacon API {}", self.urls.iter().map(|u| redact(u)).collect::<Vec<_>>().join(", "))
    }
    fn best_update_signers(&self, period: u64) -> Result<Option<u16>, Fail> {
        Ok(signers_from_json(&self.get(&format!("/eth/v1/beacon/light_client/updates?start_period={period}&count=1"))?))
    }
}

/// A Logos Core module call through `logosctl` (or anything with the same output). `argv` is the
/// command up to and including `call`, e.g. `["logosctl", "--json", "call"]`.
pub struct LogosCall {
    pub argv: Vec<String>,
}

impl LogosCall {
    /// `{"result": <value or JSON text>}` from `logosctl --json`; the module's own reply is JSON
    /// text, so it is parsed up to twice (as `modules/lez_bridge_ui/qml/logic.mjs` does for Basecamp).
    pub fn call(&self, module: &str, method: &str, args: &[&str]) -> Result<Value, Fail> {
        let (prog, pre) = self.argv.split_first().ok_or_else(|| Fail::new("logos_call is empty"))?;
        let out = Command::new(prog).args(pre).arg(module).arg(method).args(args).output().map_err(|e| Fail::new(format!("{prog}: {e}")))?;
        if !out.status.success() {
            return Err(Fail::new(format!("{module}.{method}: {}", String::from_utf8_lossy(&out.stderr).trim())));
        }
        unwrap_reply(&String::from_utf8_lossy(&out.stdout))
    }
}

pub fn unwrap_reply(text: &str) -> Result<Value, Fail> {
    let mut v: Value = serde_json::from_str(text.trim()).map_err(|e| Fail::new(format!("logosctl answer: {e}")))?;
    if let Some(r) = v.get("result") {
        v = r.clone();
    }
    for _ in 0..2 {
        if let Value::String(s) = &v {
            match serde_json::from_str(s) {
                Ok(inner) => v = inner,
                Err(_) => break,
            }
        }
    }
    Ok(v)
}

pub struct LogosBeacon {
    pub call: LogosCall,
    pub chain_id: u64,
    /// The beacon APIs of the config, for the best update's signer count only: `beacon_api_module`
    /// 0.2.0 is read here for the finality update alone (its range method's name and reply are not
    /// pinned in this repository), and the CLI fetches the update SSZ from these same APIs anyway.
    pub http: HttpBeacon,
}

impl LogosBeacon {
    /// Whether `beacon_api_module` is loaded and configured for this chain (`config_status`).
    pub fn available(&self) -> Result<(), Fail> {
        let v = self.call.call("beacon_api_module", "config_status", &[])?;
        let configured = v["ok"].as_bool() == Some(true)
            && (v["state"] == "configured" || v["chains"].as_array().is_some_and(|c| c.iter().any(|x| num(x) == Some(self.chain_id) || num(&x["chainId"]) == Some(self.chain_id))));
        if configured { Ok(()) } else { Err(Fail::new(format!("beacon_api_module is not configured for chain {}: {v}", self.chain_id))) }
    }
}

impl Beacon for LogosBeacon {
    fn finality(&self) -> Result<Finality, Fail> {
        let chain = self.chain_id.to_string();
        let v = self.call.call("beacon_api_module", "lc_request", &[&chain, "getLightClientFinalityUpdate", "{}", "", "0"])?;
        if v["ok"].as_bool() != Some(true) {
            return Err(Fail::new(format!("beacon_api_module lc_request: {v}")));
        }
        let body = match &v["body"] {
            Value::String(s) => serde_json::from_str(s).map_err(|e| Fail::new(format!("beacon_api_module body: {e}")))?,
            other => other.clone(),
        };
        finality_from_json(&body)
    }
    fn describe(&self) -> String {
        format!("Logos beacon_api_module (chain {}) via {}", self.chain_id, self.call.argv.join(" "))
    }
    fn best_update_signers(&self, period: u64) -> Result<Option<u16>, Fail> {
        self.http.best_update_signers(period)
    }
}

/// The execution chain's id, through an execution JSON-RPC or `eth_rpc_module.raw_rpc`.
pub enum Execution {
    Rpc(Vec<String>),
    Logos(LogosCall),
}

impl Execution {
    pub fn chain_id(&self, chain: u64) -> Result<u64, Fail> {
        let hexnum = |v: &Value| v.as_str().and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok());
        match self {
            Execution::Rpc(urls) => {
                let mut last = Fail::new("no execution RPC configured");
                for url in urls {
                    match agent().post(url).send_json(json!({"jsonrpc": "2.0", "id": 1, "method": "eth_chainId", "params": []})) {
                        Ok(r) => {
                            let v: Value = r.into_json().map_err(|e| Fail::new(format!("{}: {}", redact(url), e.kind())))?;
                            return hexnum(&v["result"]).ok_or_else(|| Fail::new(format!("{}: eth_chainId gave {v}", redact(url))));
                        }
                        Err(e) => last = http_fail(url, e),
                    }
                }
                Err(last)
            }
            Execution::Logos(c) => {
                let v = c.call("eth_rpc_module", "raw_rpc", &[&chain.to_string(), "eth_chainId", "[]"])?;
                hexnum(&v["result"]).or_else(|| hexnum(&v)).ok_or_else(|| Fail::new(format!("eth_rpc_module raw_rpc eth_chainId gave {v}")))
            }
        }
    }
}

/// LEZ over JSON-RPC.
pub struct LezRpc {
    pub url: String,
}

/// Bytes of an actor state as `getAccount` gives it: an array of numbers, or base64 text.
pub fn state_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Array(a) => a.iter().map(|x| x.as_u64().filter(|n| *n < 256).map(|n| n as u8)).collect(),
        Value::String(s) => base64(s),
        _ => None,
    }
}

fn base64(s: &str) -> Option<Vec<u8>> {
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

impl LezRpc {
    fn call(&self, method: &str, params: Value) -> Result<Value, Fail> {
        let r = agent().post(&self.url).send_json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).map_err(|e| http_fail(&self.url, e))?;
        let v: Value = r.into_json().map_err(|e| Fail::new(format!("{}: {}", redact(&self.url), e.kind())))?;
        if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
            return Err(Fail::new(format!("{method}: {e}")));
        }
        Ok(v["result"].clone())
    }
}

impl LezRpc {
    /// LEZ v0.4.1 `getZoneId`: the zone this sequencer's chain signs for (`0x…`), if it says.
    pub fn zone_id(&self) -> Result<Option<String>, Fail> {
        Ok(self.call("getZoneId", json!([]))?.as_str().map(|z| z.trim().to_ascii_lowercase()))
    }
}

impl Chain for LezRpc {
    fn state(&self, account: &[u8; 32], program: &[u8; 32]) -> Result<Option<Vec<u8>>, Fail> {
        let r = self.call("getAccount", json!([crate::codec::b58(account)]))?;
        let s = &r["data"]["actor_states"][crate::codec::b58(program)];
        if s.is_null() {
            return Ok(None);
        }
        state_bytes(s).map(Some).ok_or_else(|| Fail::new("getAccount: actor state is neither bytes nor base64"))
    }
    fn balance(&self, account: &[u8; 32]) -> Result<u128, Fail> {
        let r = self.call("getAccountBalance", json!([crate::codec::b58(account)]))?;
        r.as_u64().map(u128::from).or_else(|| r.as_str().and_then(|s| s.parse().ok())).ok_or_else(|| Fail::new(format!("getAccountBalance gave {r}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_reduced_to_their_host() {
        assert_eq!(redact("https://user:pw@eth.example:8545/v3/KEY?apikey=SECRET"), "https://eth.example:8545");
        assert_eq!(redact("http://127.0.0.1:3530/"), "http://127.0.0.1:3530");
        assert_eq!(redact_text("Error: error sending request for url (https://x.example/v2/SECRET/eth/v1): timed out"), "Error: error sending request for url (https://x.example timed out");
        assert!(plain("https://lodestar-sepolia.chainsafe.io") && plain("http://127.0.0.1:9/"));
        assert!(!plain("https://x.example/v3/KEY") && !plain("https://x.example?apikey=K") && !plain("https://u:p@x.example"));
    }

    #[test]
    fn finality_json_with_string_slots() {
        let v = json!({"version": "gloas", "data": {"signature_slot": "11608193", "finalized_header": {"beacon": {"slot": "11608128"}}}});
        assert_eq!(finality_from_json(&v).unwrap(), Finality { signature_slot: 11_608_193, finalized_slot: 11_608_128 });
        assert!(finality_from_json(&json!({"data": {}})).is_err());
    }

    #[test]
    fn logos_replies_are_unwrapped_up_to_twice() {
        let inner = json!({"ok": true, "body": "{\"data\":{}}"}).to_string();
        let twice = json!({"result": serde_json::to_string(&inner).unwrap()}).to_string();
        assert_eq!(unwrap_reply(&twice).unwrap()["ok"], true);
        assert_eq!(unwrap_reply(&json!({"result": {"ok": true}}).to_string()).unwrap()["ok"], true);
    }

    #[test]
    fn logos_beacon_through_a_stand_in_logosctl() {
        let dir = std::env::temp_dir().join(format!("lcf-logos-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ctl = dir.join("logosctl");
        // answers config_status and lc_request as beacon_api_module 0.2.0 shapes them: the module's
        // reply is JSON text inside logosctl's {"result": …}; lc_request's `body` is JSON text again
        let reply = |v: Value| json!({ "result": v.to_string() }).to_string();
        std::fs::write(dir.join("config_status"), reply(json!({"ok": true, "state": "configured", "chains": [11155111]}))).unwrap();
        let body = json!({"data": {"signature_slot": "100", "finalized_header": {"beacon": {"slot": "64"}}}}).to_string();
        std::fs::write(dir.join("lc_request"), reply(json!({"ok": true, "provider": "p", "body": body}))).unwrap();
        std::fs::write(
            &ctl,
            format!(
                "#!/bin/sh\n[ \"$1 $2 $3\" = '--json call beacon_api_module' ] || exit 3\n[ \"$4\" = config_status ] || [ \"$5 $6 $7\" = '11155111 getLightClientFinalityUpdate {{}}' ] || exit 4\nexec cat '{}'/\"$4\"\n",
                dir.display()
            ),
        )
        .unwrap();
        std::process::Command::new("chmod").arg("755").arg(&ctl).status().unwrap();
        let b = LogosBeacon { call: LogosCall { argv: vec![ctl.display().to_string(), "--json".into(), "call".into()] }, chain_id: 11_155_111, http: HttpBeacon { urls: vec![] } };
        b.available().unwrap();
        assert_eq!(b.finality().unwrap(), Finality { signature_slot: 100, finalized_slot: 64 });
        let off = LogosBeacon { call: LogosCall { argv: vec!["/nonexistent/logosctl".into()] }, chain_id: 1, http: HttpBeacon { urls: vec![] } };
        assert!(off.available().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signers_of_the_best_update() {
        let bits = format!("0x{}{}", "ff".repeat(57), "00".repeat(7)); // 456 of 512
        let one = json!({"version": "electra", "data": {"sync_aggregate": {"sync_committee_bits": bits}}});
        assert_eq!(signers_from_json(&json!([one.clone()])), Some(456));
        assert_eq!(signers_from_json(&one), Some(456));
        assert_eq!(signers_from_json(&one["data"]), Some(456));
        assert_eq!(signers_from_json(&json!([])), None);
        assert_eq!(signers_from_json(&json!({"code": 404})), None);
    }

    #[test]
    fn state_bytes_both_encodings() {
        assert_eq!(state_bytes(&json!([1, 2, 255])).unwrap(), vec![1, 2, 255]);
        assert_eq!(state_bytes(&json!("AQL/")).unwrap(), vec![1, 2, 255]);
        assert!(state_bytes(&json!([256])).is_none());
    }
}
