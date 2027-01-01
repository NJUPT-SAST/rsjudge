// SPDX-License-Identifier: Apache-2.0

//! The problem a submission is judged against.
//!
//! A problem is a `.tar.zst` archive whose root holds `problem.toml` and the
//! resources that file names. [`Problem::load`] extracts the archive into a
//! private directory, resolves the case paths against that directory, divides
//! the scores the configuration leaves open and checks that every referenced
//! file exists.

use std::fmt::Display;
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_compression::tokio::bufread::ZstdDecoder;
use async_tempfile::TempDir;
use tar_codec::extract::{ExtractPolicy, SymlinkPolicy};
use tar_codec::{Archive as _, ExtractError, ExtractPolicyViolation, TarArchive};
use thiserror::Error;
use tokio::fs::{File, metadata, read_to_string};
use tokio::io::BufReader;
use toml::from_str;

use crate::judger::request::cases::{CasesConfig, JudgeType, ResourceLimits, TaskType};

/// A problem loaded from a problem archive.
#[derive(Debug)]
pub struct Problem {
    /// How the outputs are judged.
    judge: JudgeType,

    /// The resource limits every case runs under.
    limits: ProblemLimits,

    /// The cases and how they are scored.
    task: ProblemTask,

    /// The score a fully accepted submission earns.
    total_score: u32,

    /// The extracted archive, removed when the problem is dropped.
    _guard: Option<TempDir>,
}

/// The resource limits of a problem, in the units the pipeline uses.
#[derive(Debug, Clone, Copy)]
pub struct ProblemLimits {
    /// The CPU time limit. `None` means unlimited.
    pub time: Option<Duration>,

    /// The wall-clock limit. `None` means unlimited.
    pub elapsed: Option<Duration>,

    /// The address-space limit in bytes. `None` means unlimited.
    pub memory: Option<NonZeroU64>,
}

/// The case layout of a problem.
#[derive(Debug, Clone)]
pub enum ProblemTask {
    /// Every case is scored on its own.
    Simple {
        /// The cases of the problem.
        cases: Vec<ProblemCase>,
    },

    /// Every subtask is scored as a whole.
    Subtask {
        /// The subtasks of the problem.
        subtasks: Vec<ProblemSubtask>,
    },
}

/// One case of a problem with resolved paths and score.
#[derive(Debug, Clone)]
pub struct ProblemCase {
    /// The input file.
    pub input: PathBuf,

    /// The answer file.
    pub answer: PathBuf,

    /// The score this case earns when it passes.
    pub score: u32,
}

/// One subtask of a problem with resolved paths and score.
#[derive(Debug, Clone)]
pub struct ProblemSubtask {
    /// The cases of the subtask.
    pub cases: Vec<ProblemCase>,

    /// The score this subtask earns when every case passes.
    pub score: u32,
}

/// A problem that could not be loaded.
#[derive(Debug, Error)]
pub enum ProblemError {
    /// The problem configuration file cannot be read.
    #[error("cannot read the problem config at {path}: {source}")]
    Read {
        /// The path of the configuration file.
        path: PathBuf,

        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// The problem configuration file cannot be parsed.
    #[error("cannot parse the problem config at {path}: {source}")]
    Parse {
        /// The path of the configuration file.
        path: PathBuf,

        /// The underlying TOML error.
        #[source]
        source: toml::de::Error,
    },

    /// The problem archive cannot be read or extracted.
    #[error("cannot read the problem archive at {path}: {source}")]
    Archive {
        /// The path of the archive.
        path: PathBuf,

        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// The problem configuration is inconsistent.
    #[error("invalid problem: {0}")]
    Invalid(String),
}

impl Problem {
    /// Load a `.tar.zst` problem archive.
    ///
    /// The archive is extracted into a private temporary directory that
    /// [`Problem`] owns, and its root must hold `problem.toml` together with
    /// the resources the file names.
    ///
    /// # Errors
    ///
    /// Returns an error when the archive cannot be read or extracted, when
    /// `problem.toml` is missing or cannot be parsed, when a case file it
    /// names is missing, or when its scores do not add up.
    pub async fn load(path: &Path) -> Result<Self, ProblemError> {
        let dir = TempDir::builder()
            .prefix("rsjudge-problem-")
            .create()
            .await
            .map_err(|source| ProblemError::Archive {
                path: path.to_owned(),
                source: tempfile_error(source),
            })?;

        if let Err(error) = extract_archive(path, dir.dir_path()).await {
            dir.drop_async().await;
            return Err(error);
        }

        let config_path = dir.dir_path().join("problem.toml");

        if !metadata(&config_path)
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            dir.drop_async().await;
            return Err(ProblemError::Invalid(
                "the archive has no problem.toml at its root".to_owned(),
            ));
        }

        let text = read_to_string(&config_path)
            .await
            .map_err(|source| ProblemError::Read {
                path: config_path.clone(),
                source,
            })?;
        let config = from_str(&text).map_err(|source| ProblemError::Parse {
            path: config_path,
            source,
        })?;

        let mut problem = Self::from_config(dir.dir_path(), config).await?;
        problem._guard = Some(dir);

        Ok(problem)
    }

    /// Remove the extracted archive asynchronously.
    pub async fn cleanup(self) {
        if let Some(dir) = self._guard {
            dir.drop_async().await;
        }
    }

    /// Build a problem from an already parsed configuration.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`load`](Self::load) for an inconsistent
    /// configuration or a missing file.
    pub async fn from_config(dir: &Path, config: CasesConfig) -> Result<Self, ProblemError> {
        let limits = limits_of(&config.resource_limits);
        validate_judge(dir, &config.judge).await?;

        let total_score = config.score.get();
        let task = match config.task {
            TaskType::Simple { cases } => {
                if cases.is_empty() {
                    return Err(ProblemError::Invalid("the problem has no cases".to_owned()));
                }

                let scores = resolve_scores(
                    total_score,
                    cases.iter().map(|case| case.score).collect(),
                    "case",
                )?;
                let mut resolved = Vec::with_capacity(cases.len());

                for (case, score) in cases.iter().zip(scores) {
                    resolved.push(ProblemCase {
                        input: check_file(dir, &case.input, "input").await?,
                        answer: check_file(dir, &case.answer, "answer").await?,
                        score,
                    });
                }

                ProblemTask::Simple { cases: resolved }
            }

            TaskType::Subtask { subtasks } => {
                if subtasks.is_empty() {
                    return Err(ProblemError::Invalid(
                        "the problem has no subtasks".to_owned(),
                    ));
                }

                let scores = resolve_scores(
                    total_score,
                    subtasks.iter().map(|subtask| subtask.score).collect(),
                    "subtask",
                )?;
                let mut resolved = Vec::with_capacity(subtasks.len());

                for (subtask, score) in subtasks.iter().zip(scores) {
                    if subtask.cases.is_empty() {
                        return Err(ProblemError::Invalid("a subtask has no cases".to_owned()));
                    }

                    let mut cases = Vec::with_capacity(subtask.cases.len());

                    for case in &subtask.cases {
                        if case.score.is_some() {
                            return Err(ProblemError::Invalid(
                                "a case inside a subtask carries a score; the subtask owns the score"
                                    .to_owned(),
                            ));
                        }

                        cases.push(ProblemCase {
                            input: check_file(dir, &case.input, "input").await?,
                            answer: check_file(dir, &case.answer, "answer").await?,
                            score: 0,
                        });
                    }

                    resolved.push(ProblemSubtask { cases, score });
                }

                ProblemTask::Subtask { subtasks: resolved }
            }
        };

        Ok(Self {
            judge: config.judge,
            limits,
            task,
            total_score,
            _guard: None,
        })
    }

    /// How the outputs are judged.
    #[must_use]
    pub fn judge(&self) -> &JudgeType {
        &self.judge
    }

    /// The resource limits every case runs under.
    #[must_use]
    pub fn limits(&self) -> ProblemLimits {
        self.limits
    }

    /// The cases and how they are scored.
    #[must_use]
    pub fn task(&self) -> &ProblemTask {
        &self.task
    }

    /// The score a fully accepted submission earns.
    #[must_use]
    pub fn total_score(&self) -> u32 {
        self.total_score
    }
}

/// Convert the configuration limits into the units of the pipeline.
///
/// A time or memory limit of zero leaves that limit unbounded. The wall-clock
/// limit gives a CPU-limited run twice its CPU time to finish.
fn limits_of(limits: &ResourceLimits) -> ProblemLimits {
    let time = (limits.time > 0).then(|| Duration::from_millis(u64::from(limits.time)));
    let elapsed = time.map(|time| time.saturating_mul(2));
    let memory = (limits.memory > 0).then(|| {
        NonZeroU64::new(u64::from(limits.memory) << 20)
            .expect("a positive megabyte limit is nonzero")
    });

    ProblemLimits {
        time,
        elapsed,
        memory,
    }
}

/// Extract a `.tar.zst` archive into `dest`.
///
/// The archive may hold regular files and directories only, every entry path
/// stays inside `dest`, and no path appears twice.
async fn extract_archive(path: &Path, dest: &Path) -> Result<(), ProblemError> {
    let file = File::open(path)
        .await
        .map_err(|source| archive_error(path, source))?;
    let reader = BufReader::new(ZstdDecoder::new(BufReader::new(file)));
    let archive = TarArchive::new(reader);
    // `ExtractPolicy` rejects symbolic links, hard links, absolute paths,
    // parent-directory components and platform prefixes; the remaining rules
    // reject special members and overwrites/duplicates before creating them.
    let policy = ExtractPolicy::default()
        .symlink_policy(SymlinkPolicy::Reject)
        .allow_hard_links(false)
        .allow_overwrites(false);

    archive
        .extract_in(dest, policy)
        .await
        .map_err(|error| extract_error(path, error))?;

    Ok(())
}

/// Map an extraction error to the [`ProblemError`] the loader reports.
fn extract_error<E: Display>(path: &Path, error: ExtractError<E>) -> ProblemError {
    match error {
        ExtractError::Archive(source) => archive_error(path, io::Error::other(source.to_string())),
        ExtractError::PolicyViolation { violation, .. } => match violation {
            ExtractPolicyViolation::SymbolicLink | ExtractPolicyViolation::HardLink => {
                ProblemError::Invalid(format!(
                    "the archive entry is not a regular file or directory: {violation}"
                ))
            }
            ExtractPolicyViolation::NameRejected { value, .. } => {
                let violation = ExtractPolicyViolation::NameRejected {
                    context: "member path",
                    value: value.clone(),
                };
                ProblemError::Invalid(format!(
                    "the archive entry `{}` is not a valid path: {violation}",
                    value
                ))
            }
            ExtractPolicyViolation::NativeSymlinkCreationUnsupported => ProblemError::Invalid(
                format!("the archive entry is not a regular file or directory: {violation}"),
            ),
        },
        ExtractError::UnsafePath { value, .. } => ProblemError::Invalid(format!(
            "the archive entry `{value}` leaves the problem root"
        )),
        ExtractError::UnsupportedMember { path, kind, .. } => ProblemError::Invalid(format!(
            "the archive entry `{}` is not a regular file or directory ({kind:?})",
            path.display()
        )),
        ExtractError::PathCollision { path } => ProblemError::Invalid(format!(
            "the archive contains `{}` more than once",
            path.display()
        )),
        ExtractError::InvalidLink { path, .. } => ProblemError::Invalid(format!(
            "the archive entry `{}` is not a valid link",
            path.display()
        )),
        ExtractError::Filesystem { source, .. } => archive_error(path, source),
        ExtractError::BlockingTask(join) => archive_error(path, io::Error::other(join.to_string())),
    }
}

/// Convert an `async-tempfile` error into the underlying I/O error.
fn tempfile_error(error: async_tempfile::Error) -> io::Error {
    match error {
        async_tempfile::Error::Io(source) => source,
        other => io::Error::other(other),
    }
}

/// Build an archive error for `path`.
fn archive_error(path: &Path, source: io::Error) -> ProblemError {
    ProblemError::Archive {
        path: path.to_owned(),
        source,
    }
}

/// Check that the files a judge references exist.
async fn validate_judge(dir: &Path, judge: &JudgeType) -> Result<(), ProblemError> {
    match judge {
        JudgeType::Classic => Ok(()),
        JudgeType::SpecialJudge { checker } => {
            check_file(dir, checker, "checker").await?;
            Ok(())
        }
        JudgeType::Interactive { interactor } => {
            check_file(dir, interactor, "interactor").await?;
            Ok(())
        }
    }
}

/// Resolve `path` against the problem directory and check that it is a file.
async fn check_file(dir: &Path, path: &Path, what: &str) -> Result<PathBuf, ProblemError> {
    let resolved = if path.is_absolute() {
        path.to_owned()
    } else {
        dir.join(path)
    };

    if !metadata(&resolved)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Err(ProblemError::Invalid(format!(
            "the {what} file `{}` does not exist",
            resolved.display()
        )));
    }

    Ok(resolved)
}

/// Give every case or subtask its score.
///
/// When none of them names a score, the problem total is divided evenly and
/// the first entries take the remainder. When all of them name one, the
/// scores must add up to the total.
fn resolve_scores(
    total: u32,
    scores: Vec<Option<NonZeroU32>>,
    what: &str,
) -> Result<Vec<u32>, ProblemError> {
    let count = scores.len();

    if count == 0 {
        return Err(ProblemError::Invalid(format!("the problem has no {what}s")));
    }

    let named = scores.iter().flatten().count();

    if named == 0 {
        let count_u32 = u32::try_from(count)
            .map_err(|_| ProblemError::Invalid(format!("the problem has too many {what}s")))?;
        let base = total / count_u32;
        let extra = usize::try_from(total % count_u32).unwrap_or(0);

        return Ok((0..count)
            .map(|index| base + u32::from(index < extra))
            .collect());
    }

    if named != scores.len() {
        return Err(ProblemError::Invalid(format!(
            "some {what}s carry a score and others do not"
        )));
    }

    let sum: u32 = scores.iter().flatten().copied().map(NonZeroU32::get).sum();

    if sum != total {
        return Err(ProblemError::Invalid(format!(
            "the {what} scores add up to {sum}, but the problem total is {total}"
        )));
    }

    Ok(scores.into_iter().flatten().map(NonZeroU32::get).collect())
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use std::path::PathBuf;

    use tar::{Builder, EntryType, Header};
    use tempfile::TempDir;
    use tokio::fs::{File, read_to_string, write};
    use toml::from_str;
    use zstd::stream::write::Encoder;

    use super::{Problem, ProblemError, ProblemTask};
    use crate::judger::request::cases::CasesConfig;

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/",
                $name
            ))
        };
    }

    const PROBLEM_SIMPLE: &str = fixture!("problem-simple.toml");
    const PROBLEM_SCORES_MISMATCH: &str = fixture!("problem-scores-mismatch.toml");
    const PROBLEM_MIXED_SCORES: &str = fixture!("problem-mixed-scores.toml");
    const PROBLEM_SUBTASK_SCORES: &str = fixture!("problem-subtask-scores.toml");
    const PROBLEM_SUBTASK_CASE_SCORE: &str = fixture!("problem-subtask-case-score.toml");
    const PROBLEM_UNLIMITED: &str = fixture!("problem-unlimited.toml");
    const PROBLEM_MISSING_CHECKER: &str = fixture!("problem-missing-checker.toml");

    async fn touch(dir: &TempDir, name: &str) {
        write(dir.path().join(name), "")
            .await
            .expect("failed to write a case file");
    }

    async fn load(dir: &TempDir) -> Result<Problem, ProblemError> {
        let text = read_to_string(dir.path().join("problem.toml"))
            .await
            .expect("failed to read the problem config");
        let config: CasesConfig = from_str(&text).expect("failed to parse the problem config");

        Problem::from_config(dir.path(), config).await
    }

    async fn problem(dir: &TempDir) -> Problem {
        load(dir).await.expect("failed to load the problem")
    }

    async fn write_config(dir: &TempDir, config: &str) {
        write(dir.path().join("problem.toml"), config)
            .await
            .expect("failed to write the config");
    }

    async fn write_archive_files(dir: &TempDir, files: &[(&str, &str)]) -> PathBuf {
        let path = dir.path().join("problem.tar.zst");
        let file = File::create(&path)
            .await
            .expect("failed to create the problem archive")
            .into_std()
            .await;
        let encoder = Encoder::new(file, 0).expect("failed to start the compressor");
        let mut archive = Builder::new(encoder);

        for (name, contents) in files {
            let mut header = Header::new_gnu();
            header.set_size(u64::try_from(contents.len()).expect("the entry fits in a tar header"));
            header.set_mode(0o644);
            header.set_cksum();
            archive
                .append_data(&mut header, name, contents.as_bytes())
                .expect("failed to append an archive entry");
        }

        let encoder = archive.into_inner().expect("failed to finish the archive");
        encoder.finish().expect("failed to finish the compression");

        path
    }

    /// Build an archive with member types and names the high-level `tar`
    /// helpers reject, such as links, special files and paths outside the root.
    async fn write_raw_archive(
        dir: &TempDir,
        entries: &[(&str, EntryType, &[u8], &str)],
    ) -> PathBuf {
        let path = dir.path().join("problem.tar.zst");
        let file = File::create(&path)
            .await
            .expect("failed to create the problem archive")
            .into_std()
            .await;
        let encoder = Encoder::new(file, 0).expect("failed to start the compressor");
        let mut archive = Builder::new(encoder);

        for &(name, kind, data, link) in entries {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(u64::try_from(data.len()).expect("the entry fits in a tar header"));
            header.set_mode(0o644);
            if !link.is_empty() {
                header
                    .set_link_name(link)
                    .expect("failed to set the link target");
            }
            // `Header::set_path` refuses `..` and absolute paths, so the test
            // writes the raw name bytes to let the loader reject them.
            let raw = header.as_old_mut();
            raw.name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            archive
                .append(&header, data)
                .expect("failed to append an archive entry");
        }

        let encoder = archive.into_inner().expect("failed to finish the archive");
        encoder.finish().expect("failed to finish the compression");

        path
    }

    #[tokio::test]
    async fn loads_a_problem_archive() {
        let dir = TempDir::new().unwrap();
        let archive = write_archive_files(
            &dir,
            &[
                ("problem.toml", PROBLEM_SIMPLE),
                ("1.in", ""),
                ("1.ans", ""),
                ("2.in", ""),
                ("2.ans", ""),
            ],
        )
        .await;

        let problem = Problem::load(&archive)
            .await
            .expect("failed to load the problem archive");

        assert_eq!(problem.total_score(), 100);
        let ProblemTask::Simple { cases } = problem.task() else {
            panic!("a simple task loaded as a subtask");
        };
        assert_eq!(cases.len(), 2);
    }

    #[tokio::test]
    async fn rejects_an_archive_without_a_config() {
        let dir = TempDir::new().unwrap();
        let archive = write_archive_files(&dir, &[("1.in", ""), ("1.ans", "")]).await;

        let error = Problem::load(&archive)
            .await
            .expect_err("an archive without a config loaded");
        assert!(
            error.to_string().contains("problem.toml"),
            "the error does not name the missing config: {error}"
        );
    }

    #[tokio::test]
    async fn rejects_archive_paths_outside_the_root() {
        let dir = TempDir::new().unwrap();
        let archive = write_raw_archive(&dir, &[("../escape", EntryType::Regular, b"", "")]).await;
        assert_matches!(Problem::load(&archive).await, Err(_));

        let dir = TempDir::new().unwrap();
        let archive = write_raw_archive(&dir, &[("/absolute", EntryType::Regular, b"", "")]).await;
        assert_matches!(Problem::load(&archive).await, Err(_));

        let dir = TempDir::new().unwrap();
        let archive = write_raw_archive(
            &dir,
            &[("nested/../../escape", EntryType::Regular, b"", "")],
        )
        .await;
        assert_matches!(Problem::load(&archive).await, Err(_));
    }

    #[tokio::test]
    async fn rejects_archive_links_and_special_members() {
        let dir = TempDir::new().unwrap();
        let archive =
            write_raw_archive(&dir, &[("link", EntryType::Symlink, b"", "problem.toml")]).await;
        let error = Problem::load(&archive)
            .await
            .expect_err("a symbolic link was extracted");
        assert!(
            error
                .to_string()
                .contains("not a regular file or directory")
        );

        let dir = TempDir::new().unwrap();
        let archive =
            write_raw_archive(&dir, &[("hard", EntryType::Link, b"", "problem.toml")]).await;
        let error = Problem::load(&archive)
            .await
            .expect_err("a hard link was extracted");
        assert!(
            error
                .to_string()
                .contains("not a regular file or directory")
        );

        let dir = TempDir::new().unwrap();
        let archive = write_raw_archive(&dir, &[("fifo", EntryType::Fifo, b"", "")]).await;
        let error = Problem::load(&archive)
            .await
            .expect_err("a special member was extracted");
        assert!(
            error
                .to_string()
                .contains("not a regular file or directory")
        );
    }

    #[tokio::test]
    async fn rejects_duplicate_members() {
        let dir = TempDir::new().unwrap();
        let archive = write_raw_archive(
            &dir,
            &[
                (
                    "problem.toml",
                    EntryType::Regular,
                    PROBLEM_SIMPLE.as_bytes(),
                    "",
                ),
                ("1.in", EntryType::Regular, b"", ""),
                ("1.in", EntryType::Regular, b"", ""),
            ],
        )
        .await;
        let error = Problem::load(&archive)
            .await
            .expect_err("a duplicate member was extracted");
        assert!(
            error.to_string().contains("more than once"),
            "the error does not name the duplicate: {error}"
        );
    }

    #[tokio::test]
    async fn loads_simple_cases_and_divides_the_total_score() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_SIMPLE).await;
        for name in ["1.in", "1.ans", "2.in", "2.ans"] {
            touch(&dir, name).await;
        }

        let problem = problem(&dir).await;

        assert_eq!(problem.total_score(), 100);
        assert_eq!(problem.limits().time.unwrap().as_millis(), 1000);
        assert_eq!(problem.limits().elapsed.unwrap().as_millis(), 2000);
        assert_eq!(problem.limits().memory.unwrap().get(), 256 << 20);

        let ProblemTask::Simple { cases } = problem.task() else {
            panic!("a simple task loaded as a subtask");
        };
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].score, 50);
        assert_eq!(cases[1].score, 50);
        assert!(cases[0].input.ends_with("1.in"));
        assert!(cases[0].answer.ends_with("1.ans"));
    }

    #[tokio::test]
    async fn loads_subtasks_with_their_own_scores() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_SUBTASK_SCORES).await;
        for name in ["1.in", "1.ans", "2.in", "2.ans"] {
            touch(&dir, name).await;
        }

        let problem = problem(&dir).await;

        let ProblemTask::Subtask { subtasks } = problem.task() else {
            panic!("a subtask task loaded as simple");
        };
        assert_eq!(subtasks.len(), 2);
        assert_eq!(subtasks[0].score, 40);
        assert_eq!(subtasks[1].score, 60);
    }

    #[tokio::test]
    async fn rejects_a_missing_case_file() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_SIMPLE).await;
        touch(&dir, "1.ans").await;
        touch(&dir, "2.in").await;
        touch(&dir, "2.ans").await;

        let error = load(&dir)
            .await
            .expect_err("a problem with a missing input loaded");
        assert!(
            error.to_string().contains("1.in"),
            "the error does not name the missing file: {error}"
        );
    }

    #[tokio::test]
    async fn rejects_scores_that_do_not_add_up() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_SCORES_MISMATCH).await;
        for name in ["1.in", "1.ans", "2.in", "2.ans"] {
            touch(&dir, name).await;
        }

        let error = load(&dir)
            .await
            .expect_err("a problem with mismatched scores loaded");
        assert!(
            error.to_string().contains("add up"),
            "the error does not mention the score total: {error}"
        );
    }

    #[tokio::test]
    async fn rejects_a_mix_of_named_and_unnamed_case_scores() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_MIXED_SCORES).await;
        for name in ["1.in", "1.ans", "2.in", "2.ans"] {
            touch(&dir, name).await;
        }

        let error = load(&dir).await.expect_err("a mixed score problem loaded");
        assert!(
            error.to_string().contains("some cases"),
            "the error does not mention the mixed scores: {error}"
        );
    }

    #[tokio::test]
    async fn rejects_a_case_score_inside_a_subtask() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_SUBTASK_CASE_SCORE).await;
        touch(&dir, "1.in").await;
        touch(&dir, "1.ans").await;

        let error = load(&dir)
            .await
            .expect_err("a subtask case with a score loaded");
        assert!(
            error.to_string().contains("the subtask owns the score"),
            "the error does not explain the subtask score: {error}"
        );
    }

    #[tokio::test]
    async fn zero_limits_mean_unlimited() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_UNLIMITED).await;
        touch(&dir, "1.in").await;
        touch(&dir, "1.ans").await;

        let problem = problem(&dir).await;

        assert_matches!(problem.limits().time, None);
        assert_matches!(problem.limits().elapsed, None);
        assert_matches!(problem.limits().memory, None);
    }

    #[tokio::test]
    async fn rejects_a_missing_checker() {
        let dir = TempDir::new().unwrap();
        write_config(&dir, PROBLEM_MISSING_CHECKER).await;
        touch(&dir, "1.in").await;
        touch(&dir, "1.ans").await;

        let error = load(&dir).await.expect_err("a missing checker loaded");
        assert!(
            error.to_string().contains("checker"),
            "the error does not mention the checker: {error}"
        );
    }
}
