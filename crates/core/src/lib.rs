//! FileStore 核心库。

pub mod accounts;
pub mod benchmark;
pub mod check_valid_for;
pub mod clock;
pub mod compression;
pub mod data;
pub mod digest;
pub mod encryption;
pub mod events;
pub mod keys;
pub mod location_preview;
pub mod locations;
pub mod maintenance;
pub mod meta;
pub mod naming;
pub mod periodic;
pub mod placement;
pub mod policy_preview;
pub mod policy_store;
pub mod recovery;
pub mod reserve;
pub mod snapshot;
pub mod storage;
pub mod tasks;
pub mod unchecked;
pub mod util;

#[cfg(test)]
mod testkit;
