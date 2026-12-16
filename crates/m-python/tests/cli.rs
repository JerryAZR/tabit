//! CLI contract: exit codes, stdout/stderr separation, fresh-state requirement,
//! and atomic plan publication.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use std::{fs, process::Command};

const BIN: &str = env!("CARGO_BIN_EXE_m-python");

fn run(work: &std::path::Path, state: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(BIN)
        .current_dir(work)
        .arg("--state")
        .arg(state)
        .args(args)
        .output()
        .expect("spawn m-python")
}

#[test]
fn success_publishes_plan_and_writes_stdout() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let out = run(
        work.path(),
        state.path(),
        &["-c", "print('hi')\nopen('f.txt','w').write('x')"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
    assert!(out.stderr.is_empty());
    let plan: serde_json::Value =
        serde_json::from_slice(&fs::read(state.path().join("plan.json")).unwrap()).unwrap();
    assert_eq!(plan["version"], 1);
    assert_eq!(plan["changes"][0]["path"], "f.txt");
    assert_eq!(plan["changes"][0]["action"], "write");
    // Host workdir untouched.
    assert!(!work.path().join("f.txt").exists());
    assert_eq!(
        fs::read_to_string(state.path().join("upper/f.txt")).unwrap(),
        "x"
    );
}

#[test]
fn uncaught_exception_exits_one_and_publishes_plan() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let out = run(
        work.path(),
        state.path(),
        &[
            "-c",
            "open('p.txt','w').write('staged')\nraise ValueError('boom')",
        ],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("boom"));
    assert!(state.path().join("plan.json").exists());
}

#[test]
fn script_file_argument_runs() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    fs::write(work.path().join("s.py"), "print('from file')").unwrap();
    let out = run(work.path(), state.path(), &["s.py"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "from file\n");
}

#[test]
fn non_empty_state_is_refused() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    fs::write(state.path().join("stale.txt"), "old").unwrap();
    let out = run(work.path(), state.path(), &["-c", "print('x')"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not empty"));
    assert!(!state.path().join("plan.json").exists());
}

#[test]
fn missing_state_option_is_refused() {
    let work = tempfile::tempdir().unwrap();
    let out = Command::new(BIN)
        .current_dir(work.path())
        .arg("-c")
        .arg("print('x')")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--state"));
}

#[test]
fn stderr_print_stays_on_stderr() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let out = run(
        work.path(),
        state.path(),
        &[
            "-c",
            "import sys\nprint('out')\nprint('err', file=sys.stderr)",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
}

#[test]
fn memory_ceiling_kills_the_worker_without_a_plan() {
    let work = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    // Allocate far beyond the 64 MiB interpreter budget. Either the soft
    // resource limit (exit 2) or the allocator hard ceiling (exit 65) ends the
    // worker; neither publishes a usable plan.
    let out = run(
        work.path(),
        state.path(),
        &[
            "-c",
            "open('staged.txt','w').write('x')\nb = bytes(200 * 1024 * 1024)",
        ],
    );
    let code = out.status.code();
    assert!(code == Some(2) || code == Some(65), "exit code {code:?}");
    assert!(!state.path().join("plan.json").exists());
}
