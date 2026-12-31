// SPDX-License-Identifier: MIT OR Apache-2.0
//! TEST ONLY. A module named `names` that hands every call to the fake backend
//! (`../../backend.mjs`, loopback) and gives its answer back unchanged, so lez_bridge makes its
//! real module-to-module calls while no wallet, key or proof is involved.

use serde_json::{json, Value};

/// The backend's address: loopback only, the port from the test's environment.
fn base() -> String {
    let port = std::env::var("FAKE_BACKEND_PORT").ok().and_then(|p| p.parse::<u16>().ok()).unwrap_or(3899);
    format!("http://127.0.0.1:{port}/names/")
}

fn ask(method: &str, args: Value) -> String {
    let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(15)).build();
    match agent.post(&(base() + method)).send_json(args) {
        Ok(r) => r.into_string().unwrap_or_default(),
        Err(e) => json!({ "success": false, "value": null, "error": format!("the fake backend doesn't answer: {e}") }).to_string(),
    }
}

#[derive(Default)]
struct StandIn;

pub trait NamesModule: Send + 'static {
    /// The public part of the wallet's settings.
    fn get_config(&mut self) -> String;
    fn granted_accounts(&mut self) -> String;
    fn request_access(&mut self, reason: String) -> String;
    fn request_access_with(&mut self, reason: String, options: String) -> String;
    fn token_sources(&mut self) -> String;
    fn propose_token_source(&mut self, token_program: String, definitions: String) -> String;
    fn declare_programs(&mut self, programs: String, reason: String) -> String;
    fn app_secret(&mut self, account: String, scope: String, context: String, tag: String, first: u64, count: u64) -> String;
    fn propose_private_call(&mut self, account: String, call: String, summary: String) -> String;
    fn propose_relayed_call(&mut self, account: String, call: String, summary: String) -> String;
    /// In no released wallet yet (`modules/NAMES-RELAY-CLAIM.md`); the backend refuses it unless the test turns it on.
    fn propose_private_relayed_call(&mut self, account: String, call: String, summary: String) -> String;
    fn resign_relayed_call(&mut self, request: String) -> String;
    fn request_status(&mut self, request: String) -> String;
    fn cancel_request(&mut self, request: String) -> String;
    /// Called once the module is wired to the host.
    fn on_context_ready(&mut self, _ctx: &RustModuleContext) {}
}

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/provider_gen.rs"));

impl NamesModule for StandIn {
    fn get_config(&mut self) -> String { ask("get_config", json!([])) }
    fn granted_accounts(&mut self) -> String { ask("granted_accounts", json!([])) }
    fn request_access(&mut self, reason: String) -> String { ask("request_access", json!([reason])) }
    fn request_access_with(&mut self, reason: String, options: String) -> String { ask("request_access_with", json!([reason, options])) }
    fn token_sources(&mut self) -> String { ask("token_sources", json!([])) }
    fn propose_token_source(&mut self, token_program: String, definitions: String) -> String { ask("propose_token_source", json!([token_program, definitions])) }
    fn declare_programs(&mut self, programs: String, reason: String) -> String { ask("declare_programs", json!([programs, reason])) }
    fn app_secret(&mut self, account: String, scope: String, context: String, tag: String, first: u64, count: u64) -> String { ask("app_secret", json!([account, scope, context, tag, first, count])) }
    fn propose_private_call(&mut self, account: String, call: String, summary: String) -> String { ask("propose_private_call", json!([account, call, summary])) }
    fn propose_relayed_call(&mut self, account: String, call: String, summary: String) -> String { ask("propose_relayed_call", json!([account, call, summary])) }
    fn propose_private_relayed_call(&mut self, account: String, call: String, summary: String) -> String { ask("propose_private_relayed_call", json!([account, call, summary])) }
    fn resign_relayed_call(&mut self, request: String) -> String { ask("resign_relayed_call", json!([request])) }
    fn request_status(&mut self, request: String) -> String { ask("request_status", json!([request])) }
    fn cancel_request(&mut self, request: String) -> String { ask("cancel_request", json!([request])) }
}

#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    install::<StandIn>();
}
