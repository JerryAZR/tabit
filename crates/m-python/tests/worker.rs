//! End-to-end worker tests: run Python against a temp workdir, assert the
//! staged plan and that the host workdir is never mutated.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use std::{fs, path::Path};

use m_python::{Action, Kind, Namespace, Plan, StagedWorkspace, build_plan, execute};

struct Fixture {
    work: tempfile::TempDir,
    state: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            work: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn put(&self, rel: &str, content: &str) {
        let path = self.work.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn run(&self, code: &str) -> (m_python::Execution, Plan) {
        let ns = Namespace::new(self.work.path()).unwrap();
        let mut staged =
            StagedWorkspace::new(self.work.path().to_path_buf(), self.state.path()).unwrap();
        let execution = execute(code.to_string(), &ns, &mut staged);
        let plan = build_plan(
            staged.workdir(),
            staged.upper_root(),
            staged.whiteouts_root(),
        )
        .unwrap();
        (execution, plan)
    }

    fn upper_text(&self, rel: &str) -> String {
        fs::read_to_string(self.state.path().join("upper").join(rel)).unwrap()
    }

    fn host_text(&self, rel: &str) -> String {
        fs::read_to_string(self.work.path().join(rel)).unwrap()
    }
}

fn actions(plan: &Plan) -> Vec<(String, Action, Option<Kind>)> {
    plan.changes
        .iter()
        .map(|c| (c.path.clone(), c.action, c.kind))
        .collect()
}

#[test]
fn write_modify_delete_rename_plan() {
    let fx = Fixture::new();
    fx.put("a.txt", "hello");
    fx.put("sub/keep.txt", "x");
    fx.put("sub/drop.txt", "y");
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
Path("b.txt").write_text("new file")
Path("a.txt").write_text("modified")
Path("sub/drop.txt").unlink()
Path("a.txt").rename("moved.txt")
Path("sub").rename("renamed")
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(
        actions(&plan),
        vec![
            ("a.txt".into(), Action::Delete, Some(Kind::File)),
            ("sub".into(), Action::Delete, Some(Kind::Directory)),
            ("renamed".into(), Action::Mkdir, None),
            ("b.txt".into(), Action::Write, None),
            ("moved.txt".into(), Action::Write, None),
            ("renamed/keep.txt".into(), Action::Write, None),
        ]
    );
    assert_eq!(fx.upper_text("moved.txt"), "modified");
    assert_eq!(fx.upper_text("renamed/keep.txt"), "x");
    // Host untouched.
    assert_eq!(fx.host_text("a.txt"), "hello");
    assert_eq!(fx.host_text("sub/drop.txt"), "y");
}

#[test]
fn read_lower_and_append_cow() {
    let fx = Fixture::new();
    fx.put("log.txt", "line1\n");
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
assert Path("log.txt").read_text() == "line1\n"
with open("log.txt", "a") as f:
    f.write("line2\n")
assert Path("log.txt").read_text() == "line1\nline2\n"
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("log.txt"), "line1\nline2\n");
    assert_eq!(fx.host_text("log.txt"), "line1\n");
    assert_eq!(
        actions(&plan),
        vec![("log.txt".into(), Action::Write, None)]
    );
}

#[test]
fn write_at_offset_copies_lower() {
    let fx = Fixture::new();
    fx.put("data.bin", "abcdef");
    let mut staged = StagedWorkspace::new(fx.work.path().to_path_buf(), fx.state.path()).unwrap();
    staged
        .write_bytes_at(Path::new("data.bin"), 2, b"XY")
        .unwrap();
    assert_eq!(staged.read_bytes(Path::new("data.bin")).unwrap(), b"abXYef");
    assert_eq!(fx.upper_text("data.bin"), "abXYef");
    assert_eq!(fx.host_text("data.bin"), "abcdef");
    // Offset past EOF is rejected.
    assert!(
        staged
            .write_bytes_at(Path::new("data.bin"), 100, b"z")
            .is_err()
    );
}

#[test]
fn exclusive_create_fails_when_visible() {
    let fx = Fixture::new();
    fx.put("taken.txt", "x");
    let mut staged = StagedWorkspace::new(fx.work.path().to_path_buf(), fx.state.path()).unwrap();
    assert!(staged.create_exclusive(Path::new("taken.txt")).is_err());
    staged.create_exclusive(Path::new("fresh.txt")).unwrap();
    assert!(staged.exists(Path::new("fresh.txt")));
    // A second exclusive create on the now-staged file also fails.
    assert!(staged.create_exclusive(Path::new("fresh.txt")).is_err());
}

#[test]
fn delete_then_recreate_directory_hides_lower_children() {
    let fx = Fixture::new();
    fx.put("d/old1.txt", "1");
    fx.put("d/old2.txt", "2");
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
# Remove the directory's children, then the directory, then recreate it.
Path("d/old1.txt").unlink()
Path("d/old2.txt").unlink()
Path("d").rmdir()
Path("d").mkdir()
Path("d/new.txt").write_text("fresh")
# The old lower children must not reappear.
assert sorted(p.name for p in Path("d").iterdir()) == ["new.txt"]
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("d/new.txt"), "fresh");
    // Final diff: delete the lower dir, recreate, write the new file.
    let acts = actions(&plan);
    assert!(acts.contains(&("d".into(), Action::Delete, Some(Kind::Directory))));
    assert!(acts.contains(&("d".into(), Action::Mkdir, None)));
    assert!(acts.contains(&("d/new.txt".into(), Action::Write, None)));
    assert!(!acts.iter().any(|(p, _, _)| p == "d/old1.txt"));
}

#[test]
fn merged_listing_hides_deleted_child() {
    let fx = Fixture::new();
    fx.put("d/a.txt", "a");
    fx.put("d/b.txt", "b");
    let (exec, _plan) = fx.run(
        r#"
from pathlib import Path
Path("d/a.txt").unlink()
assert sorted(p.name for p in Path("d").iterdir()) == ["b.txt"]
Path("d/c.txt").write_text("c")
assert sorted(p.name for p in Path("d").iterdir()) == ["b.txt", "c.txt"]
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn exclusive_create_and_exists() {
    let fx = Fixture::new();
    fx.put("taken.txt", "x");
    let (exec, _plan) = fx.run(
        r#"
from pathlib import Path
assert Path("taken.txt").exists()
assert not Path("missing.txt").exists()
with open("fresh.txt", "w") as f:
    f.write("ok")
assert Path("fresh.txt").read_text() == "ok"
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("fresh.txt"), "ok");
}

#[test]
fn rename_file_over_existing_file() {
    let fx = Fixture::new();
    fx.put("src.txt", "source");
    fx.put("dst.txt", "dest");
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
Path("src.txt").rename("dst.txt")
assert Path("dst.txt").read_text() == "source"
assert not Path("src.txt").exists()
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("dst.txt"), "source");
    let acts = actions(&plan);
    assert!(acts.contains(&("src.txt".into(), Action::Delete, Some(Kind::File))));
    assert!(acts.contains(&("dst.txt".into(), Action::Write, None)));
}

#[test]
fn uncaught_exception_still_publishes_staged_plan() {
    let fx = Fixture::new();
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
Path("partial.txt").write_text("staged before error")
raise ValueError("boom")
"#,
    );
    assert!(!exec.success);
    assert!(!exec.discard_changes);
    assert!(exec.outcome.contains("boom"));
    assert_eq!(fx.upper_text("partial.txt"), "staged before error");
    assert_eq!(
        actions(&plan),
        vec![("partial.txt".into(), Action::Write, None)]
    );
}

#[test]
fn write_outside_workdir_is_denied() {
    let fx = Fixture::new();
    // A sibling temp dir is outside the workdir.
    let outside = tempfile::tempdir().unwrap();
    let outside_virtual = Namespace::new(outside.path())
        .unwrap()
        .workdir_virtual()
        .to_owned();
    let code = format!(
        r#"
from pathlib import Path
try:
    Path({outside_virtual:?}).joinpath("nope.txt").write_text("x")
    raise AssertionError("expected PermissionError")
except PermissionError:
    pass
"#
    );
    let (exec, plan) = fx.run(&code);
    assert!(exec.success, "{}", exec.outcome);
    assert!(plan.changes.is_empty());
    assert!(!outside.path().join("nope.txt").exists());
}

#[test]
fn read_outside_workdir_is_allowed() {
    let fx = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("readable.txt"), "outside content").unwrap();
    let ns_out = Namespace::new(outside.path()).unwrap();
    let virtual_file = format!("{}/readable.txt", ns_out.workdir_virtual());
    let code = format!(
        r#"
from pathlib import Path
assert Path({virtual_file:?}).read_text() == "outside content"
"#
    );
    let (exec, _plan) = fx.run(&code);
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn empty_plan_for_read_only_script() {
    let fx = Fixture::new();
    fx.put("a.txt", "hello");
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
assert Path("a.txt").read_text() == "hello"
print("read only")
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert!(plan.changes.is_empty());
}

#[test]
fn plan_publish_and_load_roundtrip() {
    let fx = Fixture::new();
    fx.put("a.txt", "x");
    let (_exec, plan) = fx.run("from pathlib import Path\nPath('a.txt').write_text('y')\n");
    plan.publish(fx.state.path()).unwrap();
    let loaded = Plan::load(fx.state.path()).unwrap();
    assert_eq!(loaded, plan);
    assert!(fx.state.path().join("plan.json").exists());
    assert!(!fx.state.path().join("plan.json.tmp").exists());
}

#[test]
fn mkdir_parents_and_nested_writes() {
    let fx = Fixture::new();
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
Path("x/y/z").mkdir(parents=True)
Path("x/y/z/f.txt").write_text("deep")
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("x/y/z/f.txt"), "deep");
    let acts = actions(&plan);
    assert!(acts.contains(&("x".into(), Action::Mkdir, None)));
    assert!(acts.contains(&("x/y".into(), Action::Mkdir, None)));
    assert!(acts.contains(&("x/y/z".into(), Action::Mkdir, None)));
    assert!(acts.contains(&("x/y/z/f.txt".into(), Action::Write, None)));
}

#[test]
fn host_workdir_never_mutated_on_error() {
    let fx = Fixture::new();
    fx.put("keep.txt", "original");
    let before: Vec<_> = fs::read_dir(fx.work.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let (_exec, _plan) = fx.run(
        r#"
from pathlib import Path
Path("keep.txt").write_text("changed")
Path("new.txt").write_text("x")
raise RuntimeError("stop")
"#,
    );
    assert_eq!(fx.host_text("keep.txt"), "original");
    let after: Vec<_> = fs::read_dir(fx.work.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
    assert!(!fx.work.path().join("new.txt").exists());
}

#[test]
fn file_handle_write_seek_read() {
    let fx = Fixture::new();
    let (exec, _plan) = fx.run(
        r#"
with open("f.bin", "wb") as f:
    f.write(b"hello")
    f.seek(0)
    f.write(b"HE")
with open("f.bin", "rb") as f:
    assert f.read() == b"HEllo"
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("f.bin"), "HEllo");
}

#[test]
fn glob_and_rglob_scan() {
    let fx = Fixture::new();
    fx.put("pkg/a.py", "a");
    fx.put("pkg/b.py", "b");
    fx.put("pkg/sub/c.py", "c");
    fx.put("pkg/d.txt", "d");
    let (exec, _plan) = fx.run(
        r#"
from pathlib import Path
names = sorted(p.name for p in Path("pkg").glob("*.py"))
assert names == ["a.py", "b.py"], names
recursive = sorted(p.name for p in Path("pkg").rglob("*.py"))
assert recursive == ["a.py", "b.py", "c.py"], recursive
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn import_local_module() {
    let fx = Fixture::new();
    fx.put("helper.py", "VALUE = 42\n");
    let (exec, _plan) = fx.run(
        r#"
import helper
assert helper.VALUE == 42
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn rmdir_nonempty_fails() {
    let fx = Fixture::new();
    fx.put("d/child.txt", "x");
    let (exec, _plan) = fx.run(
        r#"
from pathlib import Path
try:
    Path("d").rmdir()
    raise AssertionError("expected OSError")
except OSError:
    pass
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn rename_directory_over_empty_directory() {
    let fx = Fixture::new();
    fx.put("src/f.txt", "content");
    fx.put("dst/.keep", "");
    // dst must be empty for a directory rename; remove its placeholder first.
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
Path("dst/.keep").unlink()
Path("src").rename("dst")
assert Path("dst/f.txt").read_text() == "content"
assert not Path("src").exists()
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(fx.upper_text("dst/f.txt"), "content");
    let acts = actions(&plan);
    assert!(acts.contains(&("src".into(), Action::Delete, Some(Kind::Directory))));
    assert!(acts.contains(&("dst/f.txt".into(), Action::Write, None)));
}
