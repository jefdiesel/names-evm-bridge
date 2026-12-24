// SPDX-License-Identifier: MIT OR Apache-2.0
//! The two modules this one calls, through the clients the builder generates from their
//! contracts, both `crate::modules()`: `lez_core` (an optional dependency, its contract our
//! `lez_core.lidl` through `dependency_overrides`: loaded with this module when installed) and
//! `beacon_api_module` (a required dependency). Every call has its own
//! timeout (`*_with_timeout`); a client is made per call, so nothing here is shared between
//! threads or held across a call.
//!
//! lez_core answers 0 or "" for most failures, a wallet not opened included: here a block height
//! of 0 is an error ("no wallet open"), and an empty account reply is left to `lez.rs`, which
//! treats it as an error for the instance's own accounts.

use std::time::Duration;

use crate::beacon::BeaconCalls;
use crate::lez::{LezCore, PublicTx};

/// What a call answers when `lez_core` is not running (not installed, or not loaded).
pub const LEZ_NOT_LOADED: &str = "lez_core is not loaded: run `logosctl module load lez_core` first";

/// Reads (account, balance, height, inclusion).
pub const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// The wallet open (it may sync the wallet's storage).
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// A dry run or a send: lez_core runs the program natively first, and a period update's
/// verification is long (the CLI waits minutes for the same transaction).
pub const SEND_TIMEOUT: Duration = Duration::from_secs(300);
/// Above `lc_request`'s own failover deadline.
pub const BEACON_SLACK: Duration = Duration::from_secs(10);

/// `text` with every occurrence of `secret` replaced (an error that might echo an argument).
pub fn without(text: &str, secret: &str) -> String {
    if secret.is_empty() { text.to_owned() } else { text.replace(secret, "<password>") }
}

fn lez() -> crate::lez_core::LezCoreClient {
    crate::modules().lez_core
}

/// A failed call to lez_core, in plain words when lez_core is not running: the host answers
/// `object_unavailable` ("module not loaded") for a module that is not there.
pub fn lez_call_failed(call: &str, error: &str) -> String {
    if error.contains("object_unavailable") || error.contains("not loaded") {
        format!("{LEZ_NOT_LOADED} (the host answered {call}: {})", error.trim())
    } else {
        format!("lez_core {call}: {error}")
    }
}

/// `lez_core` through the host.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostLez;

impl LezCore for HostLez {
    fn get_account_public(&self, id_hex: &str) -> Result<String, String> {
        lez().get_account_public_with_timeout(id_hex, READ_TIMEOUT).map_err(|e| lez_call_failed("get_account_public", &e.to_string()))
    }
    fn get_balance(&self, id_hex: &str, is_public: bool) -> Result<String, String> {
        lez().get_balance_with_timeout(id_hex, is_public, READ_TIMEOUT).map_err(|e| lez_call_failed("get_balance", &e.to_string()))
    }
    fn current_block_height(&self) -> Result<i64, String> {
        match lez().get_current_block_height_with_timeout(READ_TIMEOUT) {
            Ok(h) if h > 0 => Ok(h),
            Ok(_) => Err("lez_core answered block height 0: no wallet open (or the sequencer is unreachable)".to_owned()),
            Err(e) => Err(lez_call_failed("get_current_block_height", &e.to_string())),
        }
    }
    fn open(&self, config_path: &str, storage_path: &str, password: &str) -> Result<i64, String> {
        // force_rpc: reads go to the sequencer, not the wallet's local copy.
        lez().open_with_timeout(config_path, storage_path, password, true, OPEN_TIMEOUT).map_err(|e| without(&lez_call_failed("open", &e.to_string()), password))
    }
    fn send_generic_public_transaction(&self, tx: &PublicTx, dry_run: bool) -> Result<String, String> {
        // exactly the arguments `tests_send` checks (`PublicTx::lez_args`)
        let a = tx.lez_args(dry_run);
        lez()
            .send_generic_public_transaction_with_timeout(
                &a.account_ids,
                a.root_mention,
                &a.signing_requirements,
                &a.message,
                &a.payer_account_id_hex,
                &a.actor_state_program_account_ids_hex,
                &a.fee_params_json,
                a.dry_run,
                SEND_TIMEOUT,
            )
            .map_err(|e| lez_call_failed("send_generic_public_transaction", &e.to_string()))
    }
    fn poll_transaction_status(&self, tx_hash: &str) -> Result<bool, String> {
        lez().poll_transaction_status_with_timeout(tx_hash, READ_TIMEOUT).map_err(|e| lez_call_failed("poll_transaction_status", &e.to_string()))
    }
    fn list_accounts(&self) -> Result<serde_json::Value, String> {
        lez().list_accounts_with_timeout(READ_TIMEOUT).map_err(|e| lez_call_failed("list_accounts", &e.to_string()))
    }
}

/// `beacon_api_module` through the host.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostBeacon;

impl BeaconCalls for HostBeacon {
    fn init_defaults(&self) -> Result<String, String> {
        crate::modules().beacon_api_module.init_defaults_with_timeout(READ_TIMEOUT).map_err(|e| format!("beacon_api_module init_defaults: {e}"))
    }
    fn config_status(&self) -> Result<String, String> {
        crate::modules().beacon_api_module.config_status_with_timeout(READ_TIMEOUT).map_err(|e| format!("beacon_api_module config_status: {e}"))
    }
    fn lc_request(&self, chain_id: u64, endpoint: &str, params_json: &str, deadline_ms: u64) -> Result<String, String> {
        let chain = i64::try_from(chain_id).map_err(|_| "chain id out of range".to_owned())?;
        let deadline = i64::try_from(deadline_ms).map_err(|_| "deadline out of range".to_owned())?;
        // lc_request's deadline 0 means its default, 30 s
        let timeout = Duration::from_millis(if deadline_ms == 0 { 30_000 } else { deadline_ms }) + BEACON_SLACK;
        crate::modules().beacon_api_module.lc_request_with_timeout(chain, endpoint, params_json, "", deadline, timeout).map_err(|e| format!("beacon_api_module lc_request: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lez_core_that_is_not_running_is_named_with_the_command_that_fixes_it() {
        let e = lez_call_failed("open", "plugin call failed: lez_core.open: object_unavailable (module not loaded: lez_core)");
        assert!(e.starts_with("lez_core is not loaded: run `logosctl module load lez_core` first"), "{e}");
        assert!(e.contains("the host answered open: plugin call failed"), "{e}");
        // any other failure keeps the call and the host's words
        assert_eq!(lez_call_failed("get_balance", "timed out after 20s"), "lez_core get_balance: timed out after 20s");
        // the password stays out of the not-loaded answer too
        assert_eq!(without(&lez_call_failed("open", "object_unavailable open(a, b, pw-MARKER-host)"), "pw-MARKER-host"), format!("{LEZ_NOT_LOADED} (the host answered open: object_unavailable open(a, b, <password>))"));
    }
}
