//! claim_relay: `public-demo/relayer/relayer.py` (the fee payer of relayed public claims and burns) as a job of
//! this module. See `CLAIM-RELAY-PLAN.md` at the repository root: the decisions ([`core`]) are the Python's, with
//! the posting rule in LEZ blocks; the co-sign and submission stay in the operator's `lez-bridge relay-cosign`,
//! because `lez_core` has no call that co-signs or submits a transaction someone else signed.

pub mod chain;
pub mod cli;
pub mod core;
pub mod crypto;
pub mod serve;
pub mod service;
pub mod text;

#[cfg(test)]
mod agreement;
#[cfg(test)]
mod tests;
#[cfg(all(test, unix))]
pub(crate) mod service_tests;
