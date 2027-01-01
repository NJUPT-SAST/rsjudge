// SPDX-License-Identifier: Apache-2.0

//! End-to-end tests of the pipeline: compile a fixture, run it under the
//! sandbox, and inspect the report.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use rsjudge_judger::pipeline::{
    CaseOutcome, Pipeline, PipelineError, Problem, RunRequest, Verdict,
};
use rsjudge_runner::{Access, AllowRule, LandlockConfig, PhasePolicy, SeccompConfig};
use rsjudge_traits::language::config::LanguageDef;
use serde_json::{from_value, json};
use tempfile::TempDir;
use tokio::fs::{File, write};
use toml::from_str;
use zstd::stream::write::Encoder;

/// How long a compiler may take in these tests.
const COMPILE_TIMEOUT: Duration = Duration::from_secs(20);

/// The CPU time limit of the ordinary cases.
const TIME_LIMIT: Duration = Duration::from_secs(1);

/// The total elapsed-time limit of the ordinary cases.
const ELAPSED_LIMIT: Duration = Duration::from_secs(5);

/// The address-space limit of the ordinary cases.
const MEMORY_LIMIT: NonZeroU64 = NonZeroU64::new(256 << 20).unwrap();

fn gcc_available() -> bool {
    Command::new("gcc")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn executors() -> HashMap<String, LanguageDef> {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../config-demo/executors.toml"
    ));

    from_str(text).expect("cannot parse executors.toml")
}

/// Read a test fixture at compile time.
macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/",
            $name
        ))
    };
}

const HELLO_C: &str = fixture!("hello.c");
const BROKEN_C: &str = fixture!("broken.c.invalid");
const SPIN_C: &str = fixture!("spin.c");
const HELLO_CS: &str = fixture!("hello.cs");
const PROBLEM_SIMPLE: &str = fixture!("problem-simple.toml");
const PROBLEM_SUBTASK: &str = fixture!("problem-subtask.toml");
const PROBLEM_SINGLE: &str = fixture!("problem-single.toml");

fn permissive_seccomp() -> SeccompConfig {
    from_value(json!({
        "defaultAction": { "action": "SCMP_ACT_ALLOW" },
    }))
    .expect("invalid permissive profile")
}

fn phase() -> PhasePolicy {
    PhasePolicy {
        allow: vec![AllowRule {
            paths: vec!["/".into()],
            access: vec![
                Access::Read,
                Access::Execute,
                Access::Write,
                Access::Create,
                Access::Remove,
                Access::Refer,
                Access::Symlink,
            ],
        }],
    }
}

fn permissive_landlock() -> LandlockConfig {
    LandlockConfig {
        build: phase(),
        run: phase(),
    }
}

fn pipeline(seccomp: SeccompConfig) -> Pipeline {
    Pipeline::new(executors(), seccomp, permissive_landlock()).with_compile_timeout(COMPILE_TIMEOUT)
}

fn request(source: String) -> RunRequest {
    RunRequest {
        language: "C".to_owned(),
        source,
        stdin: None,
        time_limit: Some(TIME_LIMIT),
        elapsed_limit: Some(ELAPSED_LIMIT),
        memory_limit: Some(MEMORY_LIMIT),
    }
}

async fn run(pipeline: &Pipeline, source: String) -> CaseOutcome {
    pipeline
        .run(request(source))
        .await
        .expect("the pipeline failed")
}

#[tokio::test]
async fn a_hello_world_compiles_runs_and_reports() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let mut request = request(HELLO_C.to_owned());
    request.stdin = Some("rsjudge\n".to_owned());

    let outcome = pipeline(permissive_seccomp())
        .run(request)
        .await
        .expect("the pipeline failed");

    assert_eq!(outcome.verdict, Verdict::Accepted);

    let compile = outcome.compile.expect("no compile report");
    assert!(compile.success, "the compiler failed: {}", compile.stderr);

    let execution = outcome.execution.expect("no execution report");
    assert_eq!(execution.exit_code, Some(0));
    assert_eq!(execution.stdout, "hello, rsjudge\n");
    assert!(execution.max_rss_kb > 0, "the kernel reported no peak RSS");
    assert!(
        execution.elapsed_ms >= execution.cpu_time_ms,
        "the run spent less elapsed time than CPU time"
    );
}

#[tokio::test]
async fn an_unlimited_run_still_reports() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let mut request = request(HELLO_C.to_owned());
    request.stdin = Some("rsjudge\n".to_owned());
    request.time_limit = None;
    request.elapsed_limit = None;
    request.memory_limit = None;

    let outcome = pipeline(permissive_seccomp())
        .run(request)
        .await
        .expect("the unlimited run failed");

    assert_eq!(outcome.verdict, Verdict::Accepted);
    assert_eq!(
        outcome.execution.expect("no execution report").stdout,
        "hello, rsjudge\n"
    );
}

#[tokio::test]
async fn a_compile_error_reports_the_compiler_output() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let outcome = run(&pipeline(permissive_seccomp()), BROKEN_C.to_owned()).await;

    assert_eq!(outcome.verdict, Verdict::CompileError);

    let compile = outcome.compile.expect("no compile report");
    assert!(!compile.success);
    assert!(
        compile.stderr.contains("error"),
        "the compiler reported nothing: {}",
        compile.stderr
    );
    assert!(outcome.execution.is_none(), "a broken program ran");
}

#[tokio::test]
async fn a_denied_path_fails_the_open() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    // A secret file outside every path the policy grants.
    let secret_dir = TempDir::new().expect("failed to create the secret directory");
    let secret = secret_dir.path().join("answer.txt");
    write(&secret, "secret\n")
        .await
        .expect("failed to write the secret");
    let source = format!(
        r#"#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {{
    int fd = open("{}", O_RDONLY);
    if (fd >= 0) {{
        printf("the policy let the open through\n");
        close(fd);
        return 0;
    }}
    printf("the policy failed the open: errno %d\n", errno);
    return 42;
}}
"#,
        secret.display()
    );

    let mut landlock = permissive_landlock();
    // Only the system directories are readable; the secret directory is not.
    landlock.run = PhasePolicy {
        allow: vec![AllowRule {
            paths: vec![
                "/usr".into(),
                "/lib".into(),
                "/lib64".into(),
                "/etc".into(),
                "/opt".into(),
            ],
            access: vec![Access::Read],
        }],
    };
    let pipeline = Pipeline::new(executors(), permissive_seccomp(), landlock)
        .with_compile_timeout(COMPILE_TIMEOUT);

    let outcome = run(&pipeline, source).await;

    assert_eq!(outcome.verdict, Verdict::RuntimeError);

    let execution = outcome.execution.expect("no execution report");
    assert_eq!(execution.exit_code, Some(42));
    assert!(
        execution.stdout.contains("failed the open"),
        "the program did not see the denial: {}",
        execution.stdout
    );
}

#[tokio::test]
async fn a_spinning_program_hits_the_elapsed_limit() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let mut request = request(SPIN_C.to_owned());
    request.time_limit = Some(Duration::from_secs(10));
    request.elapsed_limit = Some(Duration::from_millis(300));

    let outcome = pipeline(permissive_seccomp())
        .run(request)
        .await
        .expect("the pipeline failed");

    assert_eq!(outcome.verdict, Verdict::TimeLimitExceeded);

    let execution = outcome.execution.expect("no execution report");
    assert!(execution.timed_out, "the supervisor did not stop the run");
}

fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn dotnet_available() -> bool {
    Command::new("dotnet")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

async fn write_archive(dir: &TempDir, name: &str, files: &[(&str, &str)]) -> PathBuf {
    let path = dir.path().join(name);
    let file = File::create(&path)
        .await
        .expect("failed to create the problem archive")
        .into_std()
        .await;
    let encoder = Encoder::new(file, 0).expect("failed to start the compressor");
    let mut archive = tar::Builder::new(encoder);

    for (entry_name, contents) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(u64::try_from(contents.len()).expect("the entry fits in a tar header"));
        header.set_mode(0o644);
        header.set_cksum();
        archive
            .append_data(&mut header, entry_name, contents.as_bytes())
            .expect("failed to append an archive entry");
    }

    let encoder = archive.into_inner().expect("failed to finish the archive");
    encoder.finish().expect("failed to finish the compression");

    path
}

async fn simple_problem(dir: &TempDir) -> PathBuf {
    let problem = PROBLEM_SIMPLE;
    write_archive(
        dir,
        "problem.tar.zst",
        &[
            ("problem.toml", problem),
            ("1.in", "rsjudge\n"),
            ("1.ans", "hello, rsjudge\n"),
            ("2.in", "rsjudge\n"),
            ("2.ans", "goodbye, rsjudge\n"),
        ],
    )
    .await
}

#[tokio::test]
async fn a_problem_runs_every_case_and_scores_the_submission() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let dir = TempDir::new().expect("failed to create the problem directory");
    let archive = simple_problem(&dir).await;

    let problem = Problem::load(&archive)
        .await
        .expect("failed to load the problem");
    let outcome = pipeline(permissive_seccomp())
        .judge_problem(&problem, "C", HELLO_C)
        .await
        .expect("the problem run failed");

    assert_eq!(outcome.verdict, Verdict::WrongAnswer);
    assert_eq!(outcome.score, 50);
    assert_eq!(outcome.total_score, 100);
    assert_eq!(outcome.cases.len(), 2);

    assert_eq!(outcome.cases[0].index, 1);
    assert_eq!(outcome.cases[0].verdict, Verdict::Accepted);
    assert_eq!(outcome.cases[0].score, 50);
    assert_eq!(outcome.cases[0].max_score, 50);

    assert_eq!(outcome.cases[1].index, 2);
    assert_eq!(outcome.cases[1].verdict, Verdict::WrongAnswer);
    assert_eq!(outcome.cases[1].score, 0);
    assert!(outcome.subtasks.is_empty());
}

#[tokio::test]
async fn a_failed_case_zeroes_its_subtask() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let dir = TempDir::new().expect("failed to create the problem directory");
    let problem_toml = PROBLEM_SUBTASK;
    let archive = write_archive(
        &dir,
        "problem.tar.zst",
        &[
            ("problem.toml", problem_toml),
            ("1.in", "rsjudge\n"),
            ("1.ans", "hello, rsjudge\n"),
            ("2.in", "rsjudge\n"),
            ("2.ans", "goodbye, rsjudge\n"),
        ],
    )
    .await;

    let problem = Problem::load(&archive)
        .await
        .expect("failed to load the problem");
    let outcome = pipeline(permissive_seccomp())
        .judge_problem(&problem, "C", HELLO_C)
        .await
        .expect("the problem run failed");

    assert_eq!(outcome.verdict, Verdict::WrongAnswer);
    assert_eq!(outcome.score, 0);
    assert_eq!(outcome.cases.len(), 2);
    assert_eq!(outcome.cases[0].verdict, Verdict::Accepted);
    assert_eq!(outcome.cases[1].verdict, Verdict::WrongAnswer);

    assert_eq!(outcome.subtasks.len(), 1);
    assert_eq!(outcome.subtasks[0].verdict, Verdict::WrongAnswer);
    assert_eq!(outcome.subtasks[0].score, 0);
    assert_eq!(outcome.subtasks[0].max_score, 100);
}

#[tokio::test]
async fn a_broken_submission_scores_zero_without_running() {
    if !gcc_available() {
        eprintln!("skipping: gcc is not available");
        return;
    }

    let dir = TempDir::new().expect("failed to create the problem directory");
    let archive = simple_problem(&dir).await;

    let problem = Problem::load(&archive)
        .await
        .expect("failed to load the problem");
    let outcome = pipeline(permissive_seccomp())
        .judge_problem(&problem, "C", BROKEN_C)
        .await
        .expect("the problem run failed");

    assert_eq!(outcome.verdict, Verdict::CompileError);
    assert_eq!(outcome.score, 0);
    assert!(outcome.cases.is_empty(), "a broken submission ran a case");
}

#[tokio::test]
async fn a_source_code_language_checks_and_runs_the_source() {
    if !python_available() {
        eprintln!("skipping: python3 is not available");
        return;
    }

    let dir = TempDir::new().expect("failed to create the problem directory");
    let problem_toml = PROBLEM_SINGLE;
    let archive = write_archive(
        &dir,
        "problem.tar.zst",
        &[
            ("problem.toml", problem_toml),
            ("1.in", "rsjudge\n"),
            ("1.ans", "hello, rsjudge\n"),
        ],
    )
    .await;

    let problem = Problem::load(&archive)
        .await
        .expect("failed to load the problem");
    let source = "name = input()\nprint(f\"hello, {name}\")\n";
    let outcome = pipeline(permissive_seccomp())
        .judge_problem(&problem, "Python", source)
        .await
        .expect("the problem run failed");

    assert_eq!(outcome.verdict, Verdict::Accepted);
    assert_eq!(outcome.score, 100);
    assert_eq!(outcome.cases.len(), 1);
    assert_eq!(outcome.cases[0].verdict, Verdict::Accepted);

    let compile = outcome.compile.expect("no check report");
    assert!(compile.success, "the check failed: {}", compile.stderr);
}

#[tokio::test]
async fn a_byte_code_language_compiles_then_runs_the_runtime() {
    let dir = TempDir::new().expect("failed to create the problem directory");
    let problem_toml = PROBLEM_SINGLE;
    let archive = write_archive(
        &dir,
        "problem.tar.zst",
        &[
            ("problem.toml", problem_toml),
            ("1.in", "rsjudge\n"),
            ("1.ans", "rsjudge\n"),
        ],
    )
    .await;

    let mut executors = executors();
    let def: LanguageDef = from_str(
        r#"
exec_type = "byte_code"
src_extension = "txt"
out_extension = "sh"

[compile]
command = "/usr/bin/cp {src_file} {out_file}"

[execute]
command = "/bin/sh {out_file}"
allow_exec = ["/usr/bin/cat"]
"#,
    )
    .expect("invalid language definition");
    executors.insert("ByteCodeTest".to_owned(), def);

    let problem = Problem::load(&archive)
        .await
        .expect("failed to load the problem");
    let pipeline = Pipeline::new(executors, permissive_seccomp(), permissive_landlock());
    let outcome = pipeline
        .judge_problem(&problem, "ByteCodeTest", "cat\n")
        .await
        .expect("the problem run failed");

    assert_eq!(outcome.verdict, Verdict::Accepted);
    assert_eq!(outcome.score, 100);

    let compile = outcome.compile.expect("no compile report");
    assert!(compile.success, "the compile failed: {}", compile.stderr);
}

#[tokio::test]
async fn a_missing_runtime_is_a_configuration_error() {
    let dir = TempDir::new().expect("failed to create the problem directory");
    let problem_toml = PROBLEM_SINGLE;
    let archive = write_archive(
        &dir,
        "problem.tar.zst",
        &[("problem.toml", problem_toml), ("1.in", ""), ("1.ans", "")],
    )
    .await;

    let mut executors = executors();
    let def: LanguageDef = from_str(
        r#"
exec_type = "source_code"
src_extension = "txt"

[execute]
command = "/usr/bin/rsjudge-missing-runtime-xyz {src_file}"
"#,
    )
    .expect("invalid language definition");
    executors.insert("Missing".to_owned(), def);

    let problem = Problem::load(&archive)
        .await
        .expect("failed to load the problem");
    let pipeline = Pipeline::new(executors, permissive_seccomp(), permissive_landlock());
    let error = pipeline
        .judge_problem(&problem, "Missing", "print(1)")
        .await
        .expect_err("a missing runtime was accepted");

    assert!(
        matches!(error, PipelineError::MissingRuntime { .. }),
        "the pipeline returned another error: {error}"
    );
}

#[tokio::test]
async fn compile_and_execute_environment_is_injected() {
    let mut executors = executors();
    let def: LanguageDef = from_str(
        r#"
exec_type = "byte_code"
src_extension = "txt"
out_extension = "sh"
env = { STAGE = "language" }

[compile]
command = "/bin/sh -c 'printf \"%s:%s\" \"$STAGE\" \"$COMPILE_FLAG\" > {out_file}'"
env = { STAGE = "compile", COMPILE_FLAG = "{tmp_dir}" }

[execute]
command = "/bin/sh -c 'printf \"%s \" \"$STAGE\"; IFS= read -r line < {out_file}; printf \"%s\" \"$line\"'"
env = { STAGE = "execute" }
"#,
    )
    .expect("invalid language definition");
    executors.insert("EnvTest".to_owned(), def);

    let mut request = request(String::new());
    request.language = "EnvTest".to_owned();

    let outcome = Pipeline::new(executors, permissive_seccomp(), permissive_landlock())
        .with_compile_timeout(COMPILE_TIMEOUT)
        .run(request)
        .await
        .expect("the pipeline failed");

    assert_eq!(outcome.verdict, Verdict::Accepted);
    let execution = outcome.execution.expect("no execution report");
    let mut parts = execution.stdout.splitn(2, ' ');
    assert_eq!(parts.next(), Some("execute"));
    let compiled = parts.next().expect("no compile environment");
    let (stage, tmp) = compiled.split_once(':').expect("no compile stage");
    assert_eq!(stage, "compile");
    assert!(tmp.starts_with('/'), "the path was not rendered: {tmp}");
}

#[tokio::test]
async fn a_rejected_source_reports_a_compile_error_without_pattern_details() {
    let mut executors = executors();
    let def: LanguageDef = from_str(
        r#"
exec_type = "source_code"
src_extension = "txt"
reject = ['^\s*#\s*:\s*property']

[execute]
command = "/bin/cat {src_file}"
"#,
    )
    .expect("invalid language definition");
    executors.insert("RejectTest".to_owned(), def);

    let mut request = request("#:property PublishAot=true\n".to_owned());
    request.language = "RejectTest".to_owned();

    let outcome = Pipeline::new(executors, permissive_seccomp(), permissive_landlock())
        .with_compile_timeout(COMPILE_TIMEOUT)
        .run(request)
        .await
        .expect("the pipeline failed");

    assert_eq!(outcome.verdict, Verdict::CompileError);
    let compile = outcome.compile.expect("no compile report");
    assert!(!compile.success);
    assert_eq!(compile.stderr, "code violation");
    assert!(outcome.execution.is_none());
}

#[tokio::test]
async fn a_csharp_submission_compiles_with_dotnet_and_runs() {
    if !dotnet_available() {
        eprintln!("skipping: dotnet is not available");
        return;
    }

    let mut request = request(HELLO_CS.to_owned());
    request.language = "C#".to_owned();
    request.stdin = Some("rsjudge\n".to_owned());
    // The .NET runtime reserves a large virtual address space at startup.
    request.memory_limit = None;

    let outcome = Pipeline::new(executors(), permissive_seccomp(), permissive_landlock())
        .with_compile_timeout(Duration::from_secs(120))
        .run(request)
        .await
        .expect("the pipeline failed");

    assert_eq!(
        outcome.verdict,
        Verdict::Accepted,
        "compile: {:?}",
        outcome.compile
    );
    let execution = outcome.execution.expect("no execution report");
    assert_eq!(execution.stdout, "hello, rsjudge\n");
}

#[tokio::test]
async fn a_csharp_directive_line_is_rejected_before_compilation() {
    let mut request = request("#:property PublishAot=true\nusing System;\n".to_owned());
    request.language = "C#".to_owned();

    let outcome = Pipeline::new(executors(), permissive_seccomp(), permissive_landlock())
        .with_compile_timeout(COMPILE_TIMEOUT)
        .run(request)
        .await
        .expect("the pipeline failed");

    assert_eq!(outcome.verdict, Verdict::CompileError);
    let compile = outcome.compile.expect("no compile report");
    assert!(!compile.success);
    assert_eq!(compile.stderr, "code violation");
    assert!(outcome.execution.is_none());
}
