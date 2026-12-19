// SPDX-License-Identifier: Apache-2.0

//! One execution of a compiled program under the sandbox.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command as StdCommand, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::WaitPidFlag;
use nix::unistd::Pid;
use rsjudge_runner::utils::resources::register_resource_limit;
use rsjudge_runner::utils::resources::rusage::{ResourceUsage, wait4};
use rsjudge_runner::{CapSet, Handler, LandlockSandbox, SeccompConfig, SeccompFilter, WithSeccomp};
use rsjudge_traits::resource::ResourceLimit;

use crate::pipeline::error::PipelineError;

/// How long the wait keeps polling for the exit of a killed child
/// before it gives up on the process group it no longer controls.
const KILL_GRACE: Duration = Duration::from_secs(5);

/// How long the wait sleeps between non-blocking checks.
const POLL_INTERVAL: Duration = Duration::from_millis(2);

/// One execution of a program under the sandbox.
#[derive(Debug)]
pub struct RunSpec {
    /// The program to execute.
    pub program: PathBuf,

    /// The arguments to pass to the program.
    pub args: Vec<String>,

    /// The file to connect to standard input.
    pub stdin: Option<PathBuf>,

    /// The file that receives standard output.
    pub stdout: PathBuf,

    /// The file that receives standard error.
    pub stderr: PathBuf,

    /// The working directory of the program.
    pub working_dir: PathBuf,

    /// The limits to set on the program.
    pub limits: ResourceLimit,

    /// The seccomp profile to run under.
    pub seccomp: SeccompConfig,

    /// The Landlock ruleset to install before the seccomp filter.
    pub landlock: LandlockSandbox,

    /// The total elapsed-time limit of the run. `None` means unlimited.
    pub elapsed_limit: Option<Duration>,

    /// The environment variables set for the run.
    pub env: HashMap<String, String>,
}

/// The exit of a run and the resources it used.
#[derive(Debug, Clone, Copy)]
pub struct RunExit {
    /// The exit status of the program.
    pub status: ExitStatus,

    /// The resources the program used, as `wait4` reported them.
    pub usage: Option<ResourceUsage>,
}

/// What one execution produced.
#[derive(Debug)]
pub struct RunOutput {
    /// The exit status of the program and the resources it used.
    pub exit: RunExit,

    /// Whether the wait stopped the program at the elapsed-time limit.
    pub timed_out: bool,

    /// How long the run took, as the wait measured it.
    pub elapsed: Duration,
}

/// Run `spec` to completion under the sandbox.
///
/// The child gets the Landlock ruleset and the seccomp filter installed in its
/// `pre_exec` hook, starts in a process group of its own, and is waited for
/// with `wait4` so its exit status and resource usage are reported together.
/// The elapsed-time limit is enforced by killing the process group.
///
/// # Errors
///
/// Returns an error when the filter cannot be built, when the child cannot be
/// spawned, or when waiting for it fails.
pub fn run(spec: RunSpec) -> Result<RunOutput, PipelineError> {
    let filter = SeccompFilter::from_config(&spec.seccomp, &CapSet::empty())?;

    let stdin = match &spec.stdin {
        Some(path) => Stdio::from(File::open(path)?),
        None => Stdio::null(),
    };

    let mut cmd = StdCommand::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.working_dir)
        .stdin(stdin)
        .stdout(Stdio::from(File::create(&spec.stdout)?))
        .stderr(Stdio::from(File::create(&spec.stderr)?));
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }

    // A process group of its own lets the wait stop every process the
    // submission leaves behind once the run ends.
    cmd.process_group(0);

    // The rlimits go in before the sandbox hooks, so the `setrlimit` calls
    // run while the child is still unconstrained.
    register_resource_limit(&mut cmd, &spec.limits);
    cmd.with_seccomp(Handler::with_landlock(filter, spec.landlock));

    let child = cmd.spawn()?;
    let pid = Pid::from_raw(
        i32::try_from(child.id()).map_err(|_| PipelineError::Task("invalid child pid".into()))?,
    );
    let start = Instant::now();
    let mut timed_out = false;
    let mut killed_at: Option<Instant> = None;

    let exit = loop {
        match wait4(pid, Some(WaitPidFlag::WNOHANG))? {
            Some((status, usage)) => {
                break RunExit {
                    status,
                    usage: Some(usage),
                };
            }
            None => {
                if let Some(limit) = spec.elapsed_limit
                    && !timed_out
                    && start.elapsed() >= limit
                {
                    let _ = killpg(pid, Signal::SIGKILL);
                    timed_out = true;
                    killed_at = Some(Instant::now());
                }

                if let Some(killed_at) = killed_at
                    && killed_at.elapsed() >= KILL_GRACE
                {
                    return Err(PipelineError::Task(
                        "the process group did not exit after being killed".to_owned(),
                    ));
                }

                thread::sleep(POLL_INTERVAL);
            }
        }
    };

    let elapsed = start.elapsed();

    Ok(RunOutput {
        exit,
        timed_out,
        elapsed,
    })
}

/// The CPU time and peak memory a run used, or zeros when the kernel
/// reported none.
#[must_use]
pub fn usage_of(output: &RunOutput) -> (u64, u64) {
    match output.exit.usage {
        Some(usage) => (
            u64::try_from(usage.cpu_time().as_millis()).unwrap_or(u64::MAX),
            usage.ram_usage(),
        ),
        None => (0, 0),
    }
}
