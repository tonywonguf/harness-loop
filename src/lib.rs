//! harness-loop: the capture and fast-lane stages of the self-improving
//! harness loop (Murmel epic 759622b0), and the frozen bench and gate.
//! See README.md.

pub mod bench;
pub mod capture;
pub mod classify;
pub mod cycle;
pub mod denylist;
pub mod fastlane;
pub mod gate;
pub mod ledger;
pub mod meta;
pub mod pins;
pub mod probe;
pub mod propose;
pub mod redact;
pub mod ship;
pub mod sources;
pub mod stats;
pub mod transcript;
pub mod util;
pub mod watch;
