//! Headless Logos Core operator module for the LEZ bridge.

pub mod config;
pub mod ethinit;
pub mod jobs;
pub mod log;
pub mod outbound;
pub mod relay;
pub mod secret;
pub mod status;

#[cfg(not(test))]
include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/provider_gen.rs"));

#[cfg(not(test))]
mod glue;
