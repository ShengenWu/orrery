//! Internal protocol and host for strategy subprocesses.

pub mod evidence;
#[cfg(unix)]
pub mod host;
pub mod protocol;

pub use evidence::{hash_directory, hash_packages};
#[cfg(unix)]
pub use host::{
    HostConfig, HostError, HostStage, PendingStrategyHost, StrategyHost, StrategyProcessControl,
};
pub use protocol::*;
