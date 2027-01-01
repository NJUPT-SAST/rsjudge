// SPDX-License-Identifier: Apache-2.0

//! Landlock file-access policy.
//!
//! Landlock expresses a file policy as a kernel-enforced allow-list: a ruleset
//! names the filesystem accesses it handles, and each rule grants a subset of
//! them beneath one path. Anything not granted is denied by the kernel while
//! it walks the path, so the decision is atomic with the access and inherited
//! by every thread and child process of the sandboxed program.
//!
//! This module defines the [`LandlockConfig`] read from `landlock.toml` and
//! compiles the grants of a run into a [`LandlockSandbox`], which installs the
//! ruleset in the forked child before the seccomp filter is loaded.
//!
//! The minimum supported ABI is 2 (Linux 6.1 / Debian 12), enforced with a
//! hard compatibility requirement on the ABI 2 access rights: a kernel that
//! does not provide them fails the sandbox closed, so no submission runs
//! without the policy its configuration asks for.

use std::io;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::str::from_utf8;

use glob::glob;
use landlock::{
    ABI, Access as _, AccessFs, BitFlags, CompatLevel, Compatible as _, PathBeneath, PathFd,
    Ruleset, RulesetAttr as _, RulesetCreated, RulesetCreatedAttr as _,
};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::task::spawn_blocking;

use crate::error::Result;

/// A group of filesystem accesses granted by one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// Read files and list directories.
    Read,
    /// Execute files.
    Execute,
    /// Open existing files for writing and truncate them.
    Write,
    /// Create files and directories.
    Create,
    /// Remove and rename files and directories.
    Remove,
    /// Reparent a file or link across directories.
    Refer,
    /// Create symbolic links.
    Symlink,
}

impl Access {
    /// The Landlock access rights this group grants.
    #[must_use]
    pub fn landlock(self) -> BitFlags<AccessFs> {
        match self {
            Self::Read => AccessFs::ReadFile | AccessFs::ReadDir,
            Self::Execute => AccessFs::Execute.into(),
            Self::Write => AccessFs::WriteFile | AccessFs::Truncate,
            Self::Create => {
                AccessFs::MakeReg
                    | AccessFs::MakeDir
                    | AccessFs::MakeFifo
                    | AccessFs::MakeSock
                    | AccessFs::MakeChar
                    | AccessFs::MakeBlock
            }
            Self::Remove => AccessFs::RemoveFile | AccessFs::RemoveDir,
            Self::Refer => AccessFs::Refer.into(),
            Self::Symlink => AccessFs::MakeSym.into(),
        }
    }
}

/// One rule of a phase policy: the paths and the accesses granted beneath
/// them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowRule {
    /// The paths the rule covers. A directory covers its whole subtree; a
    /// file covers only that file.
    pub paths: Vec<PathBuf>,

    /// The accesses granted beneath the paths.
    pub access: Vec<Access>,
}

/// The allow-list of one sandbox phase.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhasePolicy {
    /// The rules of the phase, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<AllowRule>,
}

impl PhasePolicy {
    /// Expand the rules into per-path grants.
    pub fn grants(&self) -> impl Iterator<Item = Grant> + '_ {
        self.allow.iter().flat_map(|rule| {
            rule.paths.iter().map(move |path| Grant {
                path: path.clone(),
                access: rule.access.clone(),
            })
        })
    }
}

/// The file-access policy read from `landlock.toml`.
///
/// ```toml
/// [build]
/// [[build.allow]]
/// paths = ["/usr", "/lib", "/etc"]
/// access = ["read"]
///
/// [run]
/// [[run.allow]]
/// paths = ["/usr", "/lib", "/etc"]
/// access = ["read"]
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandlockConfig {
    /// The policy of the compile or check step.
    #[serde(default)]
    pub build: PhasePolicy,

    /// The policy of the execution step.
    #[serde(default)]
    pub run: PhasePolicy,
}

/// One path and the accesses granted beneath it.
#[derive(Debug, Clone)]
pub struct Grant {
    /// The path to grant.
    pub path: PathBuf,

    /// The accesses to grant beneath the path.
    pub access: Vec<Access>,
}

/// A compiled Landlock policy ready to be installed in a child process.
#[derive(Debug)]
pub struct LandlockSandbox {
    /// The ruleset, created in the parent and inherited by the child. It is
    /// taken when installed, since `restrict_self` consumes the ruleset.
    ruleset: Option<RulesetCreated>,
}

impl LandlockSandbox {
    /// Compile `grants` into a ruleset for the running kernel.
    ///
    /// The ruleset is created here, in the spawning process, so a kernel
    /// without Landlock ABI 2 is reported before any child is forked and the
    /// ruleset descriptor is inherited by the child rather than created after
    /// `fork`. A kernel older than ABI 2 is refused rather than sandboxed
    /// partially.
    ///
    /// # Errors
    ///
    /// Returns an error when Landlock ABI 2 is unavailable, when a grant path
    /// cannot be opened, or when a grant names no access.
    pub fn prepare(grants: &[Grant]) -> Result<Self> {
        let mut ruleset = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V2))
            .map_err(|err| {
                io::Error::other(format!(
                    "Landlock ABI 2 or newer is required by the sandbox: {err}"
                ))
            })?
            // The ABI 3 bits add `TRUNCATE`; handling newer bits (device
            // ioctl, pathname UNIX sockets) is not part of the policy.
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(AccessFs::from_all(ABI::V3))
            .map_err(io::Error::other)?
            .create()
            .map_err(io::Error::other)?;

        for grant in grants {
            let mut access = BitFlags::<AccessFs>::EMPTY;
            for group in &grant.access {
                access |= group.landlock();
            }
            if access.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("the rule on `{}` grants no access", grant.path.display()),
                )
                .into());
            }

            let fd = PathFd::new(&grant.path)
                .map_err(|err| io::Error::other(format!("failed to open grant path: {err}")))?;
            ruleset = ruleset
                .add_rule(PathBeneath::new(fd, access))
                .map_err(io::Error::other)?;
        }

        Ok(Self {
            ruleset: Some(ruleset),
        })
    }

    /// Install the ruleset in the calling process.
    ///
    /// Sets `PR_SET_NO_NEW_PRIVS` before restricting the process, which an
    /// unprivileged `landlock_restrict_self` requires and which also blocks
    /// setuid binaries and file capabilities. Only async-signal-safe syscalls
    /// are used, so this may run from a `pre_exec` hook. The ruleset
    /// descriptor is closed before this returns, so it is not inherited by
    /// `execve`.
    ///
    /// # Errors
    ///
    /// Returns an error when the restriction cannot be applied or
    /// `no_new_privs` was not enforced.
    pub fn install(&mut self) -> io::Result<()> {
        let ruleset = self
            .ruleset
            .take()
            .ok_or_else(|| io::Error::other("the Landlock ruleset was already installed"))?;
        let status = ruleset.restrict_self().map_err(io::Error::other)?;
        if !status.no_new_privs {
            return Err(io::Error::other(
                "Landlock did not enforce no_new_privs on the child",
            ));
        }

        Ok(())
    }
}

/// Expand the glob of an `allow_exec` pattern.
///
/// A `*` matches any sequence of bytes within one path component, and `**`
/// matches zero or more path components (for example
/// `/usr/lib*/gcc/**/cc1`). A leading `~` stands for the home directory of the
/// user the step executes as, passed as `home`, so `~/.nuget/**/tools/ilc`
/// expands beneath it. A pattern without a wildcard is returned unchanged,
/// whether or not the file exists. A glob that matches nothing
/// yields no paths: toolchains place their helpers in different directories
/// across distributions (GCC uses `lib/gcc` or `lib64/gcc` on Arch and
/// `libexec/gcc` on Debian/Ubuntu), so an unmatched alternative is skipped
/// rather than refused. A helper that is actually needed but not granted then
/// fails the sandboxed step with `EACCES`.
///
/// # Errors
///
/// Returns an error when a pattern is neither absolute nor starts with `~`,
/// when `home` is `None` for a `~` pattern, or when the pattern is not a valid
/// glob.
pub async fn expand_pattern(pattern: &Path, home: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    let pattern = pattern.to_owned();
    let home = home.map(Path::to_owned);

    spawn_blocking(move || expand_pattern_with_home(&pattern, home.as_deref()))
        .await
        .map_err(io::Error::other)?
}

/// Expand `pattern`, resolving a leading `~` against `home`.
// TODO(#596): once `run_as` lands with the three-user model, the pattern is
// expected to be expanded with the execution user's permissions (in the child
// after the privilege drop) so a `~` pattern can read that user's home even
// when the supervisor cannot. Keep the traversal synchronous there for now.
fn expand_pattern_with_home(pattern: &Path, home: Option<&Path>) -> io::Result<Vec<PathBuf>> {
    let text = pattern.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the allow_exec pattern `{}` is not valid UTF-8",
                pattern.display()
            ),
        )
    })?;

    let expanded = if let Some(rest) = text.strip_prefix("~/") {
        let home = home.ok_or_else(|| missing_home(pattern))?;
        home.join(rest)
    } else if text == "~" {
        home.ok_or_else(|| missing_home(pattern))?.to_owned()
    } else if pattern.is_absolute() {
        pattern.to_owned()
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the allow_exec pattern `{}` must be an absolute path or start with ~",
                pattern.display()
            ),
        ));
    };

    let resolved = expanded.to_string_lossy();
    if !resolved.contains(['*', '?', '[']) {
        return Ok(vec![expanded]);
    }

    let matches = glob(&resolved).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid allow_exec pattern `{}`: {err}", pattern.display()),
        )
    })?;
    let mut paths = Vec::new();
    for entry in matches {
        match entry {
            Ok(path) if path.is_file() => paths.push(path),
            Ok(_) => {}
            Err(err) => {
                return Err(io::Error::other(format!(
                    "expanding allow_exec pattern `{}` failed: {err}",
                    pattern.display()
                )));
            }
        }
    }
    Ok(paths)
}

/// The error a `~` pattern raises when the execution user has no home.
fn missing_home(pattern: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "the allow_exec pattern `{}` uses ~ but the user has no home directory",
            pattern.display()
        ),
    )
}

/// The dynamic linker an ELF executable names in its `PT_INTERP` segment.
///
/// A dynamically linked program is started by the kernel through this
/// interpreter, so the sandbox must grant `execute` on it as well. Returns
/// `None` for a script or a statically linked binary.
///
/// # Errors
///
/// Returns an error when the file cannot be read or its ELF headers are
/// malformed.
pub async fn interpreter_of(path: &Path) -> io::Result<Option<PathBuf>> {
    let mut file = File::open(path).await?;
    let mut header = [0u8; 64];
    let read = file.read(&mut header).await?;
    if read < 52 || &header[..4] != b"\x7fELF" {
        return Ok(None);
    }
    let class = header[4];
    let (phoff, phentsize, phnum) = match class {
        1 => (
            u64::from(u32::from_le_bytes(header[28..32].try_into().unwrap())),
            u16::from_le_bytes(header[42..44].try_into().unwrap()),
            u16::from_le_bytes(header[44..46].try_into().unwrap()),
        ),
        2 => (
            u64::from_le_bytes(header[32..40].try_into().unwrap()),
            u16::from_le_bytes(header[54..56].try_into().unwrap()),
            u16::from_le_bytes(header[56..58].try_into().unwrap()),
        ),
        _ => return Ok(None),
    };

    file.seek(SeekFrom::Start(phoff)).await?;
    for _ in 0..phnum {
        let mut entry = vec![0u8; usize::from(phentsize)];
        if file.read_exact(&mut entry).await.is_err() {
            break;
        }
        let p_type = u32::from_le_bytes(entry[0..4].try_into().unwrap());
        if p_type != 3 {
            // PT_INTERP
            continue;
        }
        let (offset, size) = if class == 1 {
            (
                u64::from(u32::from_le_bytes(entry[4..8].try_into().unwrap())),
                u64::from(u32::from_le_bytes(entry[16..20].try_into().unwrap())),
            )
        } else {
            (
                u64::from_le_bytes(entry[8..16].try_into().unwrap()),
                u64::from_le_bytes(entry[32..40].try_into().unwrap()),
            )
        };
        if size == 0 || size > 4096 {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(offset)).await?;
        let mut raw = vec![0u8; usize::try_from(size).unwrap_or(0)];
        file.read_exact(&mut raw).await?;
        let end = raw.iter().position(|&byte| byte == 0).unwrap_or(raw.len());
        let text = from_utf8(&raw[..end])
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        return Ok(Some(PathBuf::from(text)));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::env::temp_dir;
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Command, id};

    use landlock::{AccessFs, BitFlags};
    use tokio::fs::{
        canonicalize, create_dir_all, remove_dir_all, remove_file, symlink, try_exists, write,
    };
    use toml::{from_str, to_string};

    use super::{
        Access, AllowRule, Grant, LandlockConfig, LandlockSandbox, PhasePolicy, expand_pattern,
        expand_pattern_with_home, interpreter_of,
    };

    #[test]
    fn access_groups_map_to_landlock_bits() {
        assert_eq!(
            Access::Read.landlock(),
            AccessFs::ReadFile | AccessFs::ReadDir
        );
        assert_eq!(
            Access::Execute.landlock(),
            BitFlags::from(AccessFs::Execute)
        );
        assert_eq!(
            Access::Write.landlock(),
            AccessFs::WriteFile | AccessFs::Truncate
        );
        assert!(
            Access::Create
                .landlock()
                .contains(AccessFs::MakeReg | AccessFs::MakeDir)
        );
        assert_eq!(Access::Refer.landlock(), BitFlags::from(AccessFs::Refer));
    }

    #[test]
    fn parse_a_landlock_config() {
        let config: LandlockConfig = from_str(
            r#"
[build]
[[build.allow]]
paths = ["/usr", "/lib"]
access = ["read", "execute"]

[run]
[[run.allow]]
paths = ["/usr", "/lib"]
access = ["read"]
"#,
        )
        .expect("failed to parse");

        assert_eq!(config.build.allow.len(), 1);
        assert_eq!(
            config.build.allow[0].paths,
            [Path::new("/usr"), Path::new("/lib")]
        );
        assert_eq!(
            config.build.allow[0].access,
            [Access::Read, Access::Execute]
        );
        assert_eq!(config.run.allow[0].access, [Access::Read]);
        assert_eq!(config.build.grants().count(), 2);
    }

    #[test]
    fn default_phase_has_no_grants() {
        let policy = PhasePolicy::default();
        assert_eq!(policy.grants().count(), 0);
    }

    #[test]
    fn allow_rule_is_serializable() {
        let rule = AllowRule {
            paths: vec!["/usr".into()],
            access: vec![Access::Read],
        };
        let text = to_string(&rule).expect("failed to serialize");
        assert!(text.contains("read"));
    }

    #[tokio::test]
    async fn interpreter_of_a_script_is_none() {
        let path = temp_dir().join(format!("rsjudge-elf-test-{}.txt", id()));
        write(&path, b"not an elf").await.expect("failed to write");
        let result = interpreter_of(&path).await.expect("failed to read");
        let _ = remove_file(&path).await;
        assert_matches!(result, None);
    }

    #[test]
    fn a_grant_without_access_is_refused() {
        let error = LandlockSandbox::prepare(&[Grant {
            path: PathBuf::from("/"),
            access: Vec::new(),
        }])
        .expect_err("a grant without access was accepted");
        assert!(error.to_string().contains("grants no access"));
    }

    #[tokio::test]
    async fn a_missing_grant_path_is_refused() {
        let path = temp_dir().join("rsjudge-landlock-missing-path");
        let _ = remove_dir_all(&path).await;
        assert_matches!(
            LandlockSandbox::prepare(&[Grant {
                path,
                access: vec![Access::Read],
            }]),
            Err(_),
            "a missing grant path was accepted"
        );
    }

    #[tokio::test]
    async fn a_sandbox_denies_an_ungranted_path_and_its_symlink() {
        let scratch = temp_dir().join(format!("rsjudge-landlock-test-{}", id()));
        let _ = remove_dir_all(&scratch).await;
        create_dir_all(&scratch)
            .await
            .expect("failed to create the scratch directory");
        let secret = scratch.join("answer.txt");
        write(&secret, "secret\n")
            .await
            .expect("failed to write the secret");
        let link = scratch.join("link.txt");
        symlink(&secret, &link)
            .await
            .expect("failed to create the symlink");

        let mut grants = Vec::new();
        for path in ["/usr", "/lib", "/lib64", "/etc", "/opt"] {
            if try_exists(path).await.unwrap_or(false) {
                grants.push(Grant {
                    path: PathBuf::from(path),
                    access: vec![Access::Read],
                });
            }
        }
        let cat = match canonicalize("/bin/cat").await {
            Ok(path) => path,
            Err(_) => canonicalize("/usr/bin/cat")
                .await
                .expect("cat is not available"),
        };
        if let Some(interpreter) = interpreter_of(&cat).await.expect("failed to read cat") {
            grants.push(Grant {
                path: interpreter,
                access: vec![Access::Execute, Access::Read],
            });
        }
        grants.push(Grant {
            path: cat,
            access: vec![Access::Execute, Access::Read],
        });

        let mut sandbox = LandlockSandbox::prepare(&grants).expect("failed to prepare the sandbox");
        let mut direct = Command::new("/bin/cat");
        direct.arg(&secret);
        let mut direct = unsafe {
            direct.pre_exec(move || sandbox.install());
            direct
        };
        let direct = direct.output().expect("failed to run cat");
        assert!(!direct.status.success(), "the secret was readable");

        let mut sandbox = LandlockSandbox::prepare(&grants).expect("failed to prepare the sandbox");
        let mut via_link = Command::new("/bin/cat");
        via_link.arg(&link);
        let mut via_link = unsafe {
            via_link.pre_exec(move || sandbox.install());
            via_link
        };
        let via_link = via_link.output().expect("failed to run cat");
        assert!(!via_link.status.success(), "the symlink escaped the policy");

        let _ = remove_dir_all(&scratch).await;
    }

    #[tokio::test]
    async fn a_wildcard_without_a_match_is_skipped() {
        let pattern = Path::new("/nonexistent-rsjudge-prefix/*/cc1");
        let expanded = expand_pattern(pattern, None)
            .await
            .expect("an unmatched wildcard failed");
        assert!(expanded.is_empty());
    }

    #[tokio::test]
    async fn glob_expands_stars_and_double_stars() {
        let root = temp_dir().join(format!("rsjudge-glob-test-{}", id()));
        let _ = remove_dir_all(&root).await;
        let gcc = root
            .join("lib64")
            .join("gcc")
            .join("x86_64-linux-gnu")
            .join("16");
        create_dir_all(&gcc)
            .await
            .expect("failed to create the glob tree");
        let cc1 = gcc.join("cc1");
        write(&cc1, b"x")
            .await
            .expect("failed to write the fixture");

        let pattern = root.join("lib*/gcc/**/cc1");
        let expanded = expand_pattern(&pattern, None)
            .await
            .expect("failed to expand the glob");
        assert_eq!(expanded, vec![cc1]);

        let _ = remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn tilde_expands_against_the_home_directory() {
        let root = temp_dir().join(format!("rsjudge-home-test-{}", id()));
        let _ = remove_dir_all(&root).await;
        let tools = root.join(".nuget").join("packages").join("ilc").join("1.0");
        create_dir_all(&tools)
            .await
            .expect("failed to create the home tree");
        let ilc = tools.join("ilc");
        write(&ilc, b"x")
            .await
            .expect("failed to write the fixture");

        let expanded = expand_pattern_with_home(Path::new("~/.nuget/**/ilc"), Some(root.as_path()))
            .expect("failed to expand the home pattern");
        assert_eq!(expanded, vec![ilc]);

        let unknown = expand_pattern_with_home(Path::new("~/.nuget/ilc"), Some(root.as_path()))
            .expect("a literal home pattern failed");
        assert_eq!(unknown, vec![root.join(".nuget").join("ilc")]);

        assert_matches!(
            expand_pattern_with_home(Path::new("~/.nuget/**/ilc"), None),
            Err(_)
        );

        let _ = remove_dir_all(&root).await;
    }
}
