// SPDX-License-Identifier: MIT OR Apache-2.0
//! `lc_follower`: the RFP-021 update-submitting component (Usability #3) as a library and the
//! `lc-follower` daemon. See `README.md` in this crate for the operator journey and the deferral
//! strategy (Reliability #10).

pub mod codec;
pub mod config;
pub mod engine;
pub mod plan;
pub mod sources;
pub mod status;
pub mod submit;

use engine::{Beacon, Fail};
use plan::Finality;

impl Beacon for Box<dyn Beacon> {
    fn finality(&self) -> Result<Finality, Fail> {
        (**self).finality()
    }
    fn describe(&self) -> String {
        (**self).describe()
    }
    // Every trait method must be forwarded: a missing one silently takes the trait's default
    // (for this one `Ok(None)`, which would switch the period gate's signer checks off).
    fn best_update_signers(&self, period: u64) -> Result<Option<u16>, Fail> {
        (**self).best_update_signers(period)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed;
    impl Beacon for Fixed {
        fn finality(&self) -> Result<Finality, Fail> {
            Err(Fail::new("not used"))
        }
        fn describe(&self) -> String {
            "fixed".into()
        }
        fn best_update_signers(&self, period: u64) -> Result<Option<u16>, Fail> {
            Ok(Some(400 + period as u16))
        }
    }

    #[test]
    fn a_boxed_beacon_forwards_every_method() {
        let b: Box<dyn Beacon> = Box::new(Fixed);
        assert_eq!(b.describe(), "fixed");
        assert_eq!(b.best_update_signers(78).unwrap(), Some(478));
    }
}

/// The wall clock.
pub struct WallClock;

impl engine::Clock for WallClock {
    fn now_ms(&self) -> u64 {
        status::now_ms()
    }
}
