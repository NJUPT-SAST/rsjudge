// SPDX-License-Identifier: Apache-2.0

//! Sandbox installation in the forked child.
//!
//! A child installs its sandbox through `pre_exec` hooks, in a fixed order:
//! the Landlock ruleset first, then the seccomp filter. Landlock's
//! `landlock_restrict_self` is loaded before the filter so the syscalls it
//! needs are not yet constrained, and the filter goes on last because once it
//! is loaded it constrains every later syscall, including `execve`.
//!
//! Both steps only make async-signal-safe syscalls, so they may run after
//! `fork`.

use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Command as StdCommand;

use crate::config::SeccompFilter;
use crate::landlock::LandlockSandbox;

/// The sandbox a child installs for itself before `exec`.
pub struct Handler {
    /// The seccomp filter to install, when the profile carries one.
    filter: Option<SeccompFilter>,

    /// The Landlock ruleset to install before the filter.
    landlock: Option<LandlockSandbox>,
}

impl Handler {
    /// A sandbox that installs `filter` on its own.
    pub fn seccomp(filter: SeccompFilter) -> Self {
        Self {
            filter: Some(filter),
            landlock: None,
        }
    }

    /// A sandbox that installs `landlock` and then `filter`.
    ///
    /// The Landlock ruleset is applied first, then the seccomp filter, so the
    /// child starts `execve` under both.
    pub fn with_landlock(filter: SeccompFilter, landlock: LandlockSandbox) -> Self {
        Self {
            filter: Some(filter),
            landlock: Some(landlock),
        }
    }

    /// A sandbox that installs only the Landlock ruleset.
    ///
    /// Used for the compile step, which runs the toolchain rather than the
    /// judged program and therefore does not get the program seccomp profile.
    pub fn landlock_only(landlock: LandlockSandbox) -> Self {
        Self {
            filter: None,
            landlock: Some(landlock),
        }
    }

    /// Register the sandbox as a `pre_exec` hook on `cmd`.
    pub(crate) fn register(cmd: &mut StdCommand, mut handler: Self) {
        let install = move || -> io::Result<()> { handler.install() };

        // SAFETY: `Handler::install` performs only async-signal-safe
        // syscalls: the Landlock syscalls, `prctl` and `seccomp`.
        unsafe { cmd.pre_exec(install) };
    }

    /// Install the sandbox in the calling process.
    ///
    /// # Errors
    ///
    /// Propagates any error the Landlock or filter installation raises. Either
    /// leaves the child without a sandbox, so the failing hook stops the child
    /// before `exec`.
    fn install(&mut self) -> io::Result<()> {
        if let Some(landlock) = &mut self.landlock {
            landlock.install()?;
        }

        if let Some(filter) = &self.filter {
            filter.load()?;
        }

        Ok(())
    }
}
