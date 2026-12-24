// SPDX-License-Identifier: MIT OR Apache-2.0
//! Ethereum's newest finality, for `head`'s lag: through the Logos Ethereum core module
//! `beacon_api_module` (0.2.0, `logos-co/logos-evm-beacon-api-module` at `aca138e`) by default, or a
//! beacon API directly. Only the two slots are read; this module verifies nothing about Ethereum
//! itself (the store on LEZ is the verified head).

use serde_json::{json, Value};
use std::time::Duration;

fn num(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// `(signature_slot, finalized_slot)` from a finality update in the beacon API's JSON.
pub fn finality(v: &Value) -> Result<(u64, u64), String> {
    let d = if v.get("data").is_some() { &v["data"] } else { v };
    match (num(&d["signature_slot"]), num(&d["finalized_header"]["beacon"]["slot"])) {
        (Some(s), Some(f)) => Ok((s, f)),
        _ => Err("the finality update has no signature_slot or finalized_header.beacon.slot".into()),
    }
}

/// Parses a module reply up to twice (Basecamp may serialise it again) and unwraps
/// `beacon_api_module`'s `{ok, body}`, whose `body` is the provider's JSON text.
pub fn from_beacon_module(reply: Value) -> Result<(u64, u64), String> {
    let mut v = reply;
    for _ in 0..2 {
        if let Some(Ok(p)) = v.as_str().map(serde_json::from_str::<Value>) {
            v = p;
        }
    }
    if v["ok"].as_bool() != Some(true) {
        return Err(format!("beacon_api_module: {v}"));
    }
    let body = match &v["body"] {
        Value::String(s) => serde_json::from_str(s).map_err(|e| format!("beacon_api_module body: {e}"))?,
        other => other.clone(),
    };
    finality(&body)
}

/// After the beacon module failed to answer, it is not asked again for this long (`auto` then
/// reads the beacon API at once instead of waiting on a module that is not there).
const ABSENT_FOR_MS: u64 = 600_000;
static ABSENT_UNTIL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(not(test))]
pub fn via_logos_module(chain_id: u64) -> Result<(u64, u64), String> {
    use logos_rust_sdk::LogosModuleSDK;
    use std::sync::atomic::Ordering;
    let now = crate::now_ms();
    if now < ABSENT_UNTIL_MS.load(Ordering::Relaxed) {
        return Err("beacon_api_module did not answer recently; asked again after 10 minutes".into());
    }
    let args = json!([chain_id, "getLightClientFinalityUpdate", "{}", "", 2500]);
    // On the module's thread (an SDK call), so bounded at 3 s; after a failure not asked again for
    // 10 minutes, so `head` answers at once while the module is absent.
    let r = LogosModuleSDK::new().plugin("beacon_api_module").call_json_with_timeout("lc_request", &args, Duration::from_secs(3));
    match r {
        Ok(v) => from_beacon_module(v),
        Err(e) => {
            ABSENT_UNTIL_MS.store(now + ABSENT_FOR_MS, Ordering::Relaxed);
            Err(format!("beacon_api_module is not available: {e}"))
        }
    }
}

#[cfg(test)]
pub fn via_logos_module(_chain_id: u64) -> Result<(u64, u64), String> {
    let _ = (json!(null), ABSENT_FOR_MS, &ABSENT_UNTIL_MS);
    crate::tests::STAND_IN_BEACON_MODULE.with(|s| s.borrow().clone()).map(from_beacon_module).unwrap_or_else(|| Err("beacon_api_module is not available: no module (unit test)".into()))
}

pub fn via_rpc(url: &str) -> Result<(u64, u64), String> {
    let u = format!("{}/eth/v1/beacon/light_client/finality_update", url.trim_end_matches('/'));
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(4)).timeout(Duration::from_secs(8)).user_agent("lez-light-client/0.1").build();
    let host = crate::chain::redact(url);
    let v: Value = match agent.get(&u).set("Accept", "application/json").call() {
        Ok(r) => r.into_json().map_err(|e| format!("{host}: {}", e.kind()))?,
        Err(ureq::Error::Status(code, _)) => return Err(format!("{host}: HTTP {code}")),
        Err(ureq::Error::Transport(t)) => return Err(format!("{host}: {}", t.kind())),
    };
    finality(&v)
}
