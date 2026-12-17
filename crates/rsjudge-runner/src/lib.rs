// SPDX-License-Identifier: Apache-2.0

#![cfg_attr(not(test), warn(clippy::print_stdout, clippy::print_stderr))]
#![cfg_attr(feature = "setgroups", feature(setgroups))]

pub use capctl::CapSet;

pub use crate::error::{Error, Result};
pub use crate::utils::cap_handle::{Cap, CapHandle};

mod config;
mod error;

mod handler;
pub mod landlock;
mod macros;
mod run_as;
pub mod utils;
pub use config::{Action, SeccompConfig, SeccompFilter};
pub use handler::Handler;
pub use landlock::{Access, AllowRule, Grant, LandlockConfig, LandlockSandbox, PhasePolicy};
pub use run_as::{DropBoundingCaps, RunAs, WithSeccomp};
pub use utils::resources::rusage::ResourceUsage;

pub mod user;
