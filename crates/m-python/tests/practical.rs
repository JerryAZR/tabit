//! Practical agent workloads and the supported Python subset. These pin the
//! idioms an agent actually writes (bulk transforms, reporting, stdlib use) and
//! document the interpreter's known limitations so the advertised subset stays
//! evidence-backed rather than aspirational.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use std::fs;

use m_python::{Action, Namespace, Plan, StagedWorkspace, build_plan, execute};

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
}

/// The canonical agent job: read a set of files, transform them, write them
/// back, and emit a report. The host must stay untouched until authorization.
#[test]
fn bulk_json_migration_with_report() {
    let fx = Fixture::new();
    fx.put("src/a.json", r#"{"name":"a","version":1}"#);
    fx.put("src/b.json", r#"{"name":"b","version":2}"#);
    fx.put("src/notes.txt", "unchanged");
    let (exec, plan) = fx.run(
        r#"
import json, os, re
from pathlib import Path
changed = []
for p in sorted(Path("src").glob("*.json"), key=lambda p: p.name):
    data = json.loads(p.read_text())
    data["version"] += 1
    data["migrated"] = True
    p.write_text(json.dumps(data, indent=2))
    changed.append(p.name)
assert "a.json" in os.listdir("src")
os.makedirs("out/nested", exist_ok=True)
Path("out/nested/report.txt").write_text("migrated: " + ",".join(changed))
assert re.search(r"unchanged", Path("src/notes.txt").read_text())
print("migrated", changed)
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert_eq!(exec.outcome, "None"); // print goes to stdout; final value is None
    // Both JSON files rewritten, report created, directories implied.
    let writes: Vec<_> = plan
        .changes
        .iter()
        .filter(|c| c.action == Action::Write)
        .map(|c| c.path.as_str())
        .collect();
    assert!(writes.contains(&"src/a.json"));
    assert!(writes.contains(&"src/b.json"));
    assert!(writes.contains(&"out/nested/report.txt"));
    let migrated: serde_json::Value = serde_json::from_str(&fx.upper_text("src/a.json")).unwrap();
    assert_eq!(migrated["version"], 2);
    assert_eq!(migrated["migrated"], true);
    assert_eq!(
        fx.upper_text("out/nested/report.txt"),
        "migrated: a.json,b.json"
    );
    // Host untouched.
    assert_eq!(
        fs::read_to_string(fx.work.path().join("src/a.json")).unwrap(),
        r#"{"name":"a","version":1}"#
    );
    assert!(!fx.work.path().join("out").exists());
}

/// Read-only analysis: walk a tree, compute, print a summary. No changes.
#[test]
fn read_only_tree_analysis_produces_empty_plan() {
    let fx = Fixture::new();
    fx.put("pkg/a.py", "print(1)\n");
    fx.put("pkg/b.py", "print(2)\nprint(3)\n");
    fx.put("pkg/sub/c.py", "\n");
    let (exec, plan) = fx.run(
        r#"
from pathlib import Path
total_lines = 0
files = 0
for p in Path("pkg").rglob("*.py"):
    files += 1
    total_lines += len(p.read_text().splitlines())
print(f"{files} files, {total_lines} lines")
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
    assert!(plan.changes.is_empty());
}

/// The stdlib modules and language idioms agents rely on, pinned as working.
#[test]
fn supported_stdlib_and_idioms() {
    let fx = Fixture::new();
    fx.put("in.txt", "l1\nl2\nl3");
    let (exec, _plan) = fx.run(
        r#"
import json, re, os, collections, itertools, math, datetime, csv, statistics, random
from pathlib import Path
assert [x * 2 for x in range(5)] == [0, 2, 4, 6, 8]
assert {k: v for k, v in enumerate(["a", "b"])} == {0: "a", 1: "b"}
name = "world"
assert f"hello {name}" == "hello world"
class Thing:
    def __init__(self, x):
        self.x = x
    def double(self):
        return self.x * 2
assert Thing(3).double() == 6
assert list(zip([1, 2], [3, 4])) == [(1, 3), (2, 4)]
assert list(itertools.chain([1], [2])) == [1, 2]
assert collections.Counter("aab")["a"] == 2
assert math.sqrt(9) == 3.0
assert statistics.mean([1, 2, 3]) == 2
assert json.loads('{"k": 1}')["k"] == 1
assert re.sub(r"a+", "X", "baaan") == "bXn"
assert Path("in.txt").read_text().splitlines() == ["l1", "l2", "l3"]
assert isinstance(os.environ, dict)
print("subset ok")
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

// ---- Known interpreter limitations (documented, pinned) -------------------
// These are Monty 1.7 surface limits, not overlay bugs. Pinning them keeps the
// advertised subset honest and flags any upstream change.

#[test]
fn limitation_posixpath_has_no_ordering() {
    let fx = Fixture::new();
    fx.put("d/a.txt", "a");
    fx.put("d/b.txt", "b");
    let (exec, _plan) = fx.run(
        r#"
from pathlib import Path
try:
    sorted(Path("d").glob("*.txt"))
    raise AssertionError("expected TypeError")
except TypeError:
    pass
# The supported form sorts by a key.
assert [p.name for p in sorted(Path("d").glob("*.txt"), key=lambda p: p.name)] == ["a.txt", "b.txt"]
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn limitation_file_iteration_needs_seek_or_splitlines() {
    let fx = Fixture::new();
    fx.put("in.txt", "l1\nl2");
    let (exec, _plan) = fx.run(
        r#"
from pathlib import Path
# Iterating a freshly opened handle is not supported in the sync context.
try:
    with open("in.txt") as f:
        list(f)
    raise AssertionError("expected NotImplementedError")
except NotImplementedError:
    pass
# Supported alternatives (iteration keeps line endings, like CPython):
assert Path("in.txt").read_text().splitlines() == ["l1", "l2"]
with open("in.txt") as f:
    f.seek(0)
    assert list(f) == ["l1\n", "l2"]
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn limitation_missing_modules() {
    let fx = Fixture::new();
    let (exec, _plan) = fx.run(
        r#"
try:
    import textwrap
    raise AssertionError("textwrap unexpectedly available")
except ModuleNotFoundError:
    pass
try:
    import string
    raise AssertionError("string unexpectedly available")
except ModuleNotFoundError:
    pass
try:
    import shutil
    raise AssertionError("shutil unexpectedly available")
except ModuleNotFoundError:
    pass
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}

#[test]
fn limitation_os_environ_is_a_snapshot() {
    let fx = Fixture::new();
    // Each os.environ access builds a fresh snapshot dict; writes do not
    // persist, and os.getenv reads the host env (no subprocesses in the
    // worker). Documented for v1.
    let (exec, _plan) = fx.run(
        r#"
import os
assert isinstance(os.environ, dict)
os.environ["TABIT_PROBE"] = "1"
assert "TABIT_PROBE" not in os.environ
assert os.getenv("TABIT_PROBE") is None
"#,
    );
    assert!(exec.success, "{}", exec.outcome);
}
