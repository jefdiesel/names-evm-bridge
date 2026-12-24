//! Logos Core SDK glue (compiled only outside `#[cfg(test)]`, where `logos-module-builder`
//! generates `generated/provider_gen.rs` from the LIDL contracts).

use crate::jobs::{Deps, EventSink, Operator, SystemClock, DEP_TIMEOUT_S};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

const DEP_TIMEOUT: Duration = Duration::from_secs(DEP_TIMEOUT_S);

struct RealDeps;

impl Deps for RealDeps {
    fn eth_block(&self, chain_id: i64) -> Result<String, String> {
        crate::modules()
            .eth_rpc_module
            .block_number_with_timeout(chain_id, DEP_TIMEOUT)
            .map_err(|e| e.to_string())
    }

    fn lez_height(&self) -> Result<i64, String> {
        crate::lez_core_iface::LezCoreIfaceClient::bind("lez_core")
            .get_current_block_height_with_timeout(DEP_TIMEOUT)
            .map_err(|e| e.to_string())
    }

    fn eth_init_defaults(&self) -> Result<String, String> {
        crate::modules()
            .eth_rpc_module
            .init_defaults_with_timeout(DEP_TIMEOUT)
            .map_err(|e| e.to_string())
    }

    fn eth_raw_rpc(
        &self,
        chain_id: i64,
        method: &str,
        params_json: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        crate::modules()
            .eth_rpc_module
            .raw_rpc_with_timeout(chain_id, method, params_json, timeout)
            .map_err(|e| e.to_string())
    }

    fn node_get(&self, url: &str, path: &str, stop: &AtomicBool) -> Result<serde_json::Value, String> {
        crate::outbound::http::get_json(url, path, stop, crate::outbound::http::GET_TIMEOUT)
    }

    fn lez_open(&self, config_path: &str, storage_path: &str, password: &str) -> Result<i64, String> {
        // force_rpc: reads go to the sequencer, not the wallet's local copy (as lez_light_client opens it)
        lez()
            .open_with_timeout(config_path, storage_path, password, true, LEZ_OPEN_TIMEOUT)
            .map_err(|e| crate::relay::cli::without(&lez_call_failed("open", &e.to_string()), password))
    }

    fn lez_account(&self, id_hex: &str) -> Result<String, String> {
        lez()
            .get_account_public_with_timeout(id_hex, LEZ_READ_TIMEOUT)
            .map_err(|e| lez_call_failed("get_account_public", &e.to_string()))
    }

    fn lez_balance(&self, id_hex: &str) -> Result<String, String> {
        lez()
            .get_balance_with_timeout(id_hex, true, LEZ_READ_TIMEOUT)
            .map_err(|e| lez_call_failed("get_balance", &e.to_string()))
    }

    fn lez_sequencer_addr(&self) -> Result<String, String> {
        lez()
            .get_sequencer_addr_with_timeout(LEZ_READ_TIMEOUT)
            .map_err(|e| lez_call_failed("get_sequencer_addr", &e.to_string()))
    }
}

/// claim_relay's `lez_core` timeouts (lez_light_client's: reads 20 s; the open, which may sync the wallet, 60 s).
const LEZ_READ_TIMEOUT: Duration = Duration::from_secs(crate::jobs::RELAY_READ_TIMEOUT_S);
const LEZ_OPEN_TIMEOUT: Duration = Duration::from_secs(crate::jobs::RELAY_OPEN_TIMEOUT_S);

/// A client per call (nothing shared between threads), bound to the `lez_core` module that provides `lez_core_iface`.
fn lez() -> crate::lez_core_iface::LezCoreIfaceClient {
    crate::lez_core_iface::LezCoreIfaceClient::bind("lez_core")
}

/// A failed call to lez_core, in plain words when lez_core is not running (the host answers `object_unavailable`).
fn lez_call_failed(call: &str, error: &str) -> String {
    if error.contains("object_unavailable") || error.contains("not loaded") {
        format!("lez_core is not loaded: run `logosctl module load lez_core` first (the host answered {call}: {})", error.trim())
    } else {
        format!("lez_core {call}: {error}")
    }
}

struct RealEventSink;

impl EventSink for RealEventSink {
    fn job_state(&self, job: &str, state: &str) {
        crate::emit_job_state(job, state);
    }

    fn step_done(&self, job: &str, detail: &str) {
        crate::emit_step_done(job, detail);
    }

    fn alarm(&self, job: &str, level: &str, message: &str) {
        crate::emit_alarm(job, level, message);
    }
}

struct OperatorModule {
    op: Operator,
}

impl Default for OperatorModule {
    fn default() -> Self {
        Self {
            op: Operator::new(
                Arc::new(RealDeps),
                Arc::new(SystemClock),
                Arc::new(RealEventSink),
                None,
            ),
        }
    }
}

impl crate::LezBridgeOperatorModule for OperatorModule {
    fn on_context_ready(&mut self, ctx: &crate::RustModuleContext) {
        if !ctx.instance_persistence_path.is_empty() {
            self.op
                .set_persistence_dir(PathBuf::from(&ctx.instance_persistence_path));
        }
    }

    fn configure(&mut self, json: String) -> String {
        self.op.configure(&json)
    }

    fn start(&mut self, job: String) -> String {
        self.op.start(&job)
    }

    fn stop(&mut self, job: String) -> String {
        self.op.stop(&job)
    }

    fn status(&mut self) -> String {
        self.op.status()
    }

    fn run_once(&mut self, job: String) -> String {
        self.op.run_once(&job)
    }

    fn plan(&mut self, job: String) -> String {
        self.op.plan(&job)
    }

    fn about_to_unload(&mut self) -> logos_rust_sdk::Shutdown {
        let _ = self.op.shutdown();
        logos_rust_sdk::Shutdown::Synchronous
    }
}

#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    crate::install::<OperatorModule>();
}
