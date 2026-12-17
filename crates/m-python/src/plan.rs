//! Worker-side derivation of the effective final change set from the staged
//! upper tree and its tombstones, relative to the host workdir. The data
//! types and validation live in `tabit-python-plan` (shared with the core
//! tool that reads and applies the plan). There is no rename journal: a
//! rename is a delete plus a write/mkdir. Application order is baked in:
//! deletes deepest-first, then directories shallowest-first, then file writes.

use std::{
    fs,
    path::{Path, PathBuf},
};

use tabit_python_plan::{Action, Change, Kind, PLAN_VERSION, Plan};

/// Derive the final diff from the staged trees and the host workdir.
pub fn build_plan(workdir: &Path, upper: &Path, whiteouts: &Path) -> std::io::Result<Plan> {
    let mut deletes: Vec<Change> = Vec::new();
    let mut mkdirs: Vec<Change> = Vec::new();
    let mut writes: Vec<Change> = Vec::new();

    for entry in walkdir::WalkDir::new(upper).min_depth(1) {
        let entry = entry.map_err(io_err)?;
        let rel = entry.path().strip_prefix(upper).map_err(io_err)?;
        let Some(path) = rel_to_string(rel) else {
            continue;
        };
        let lower = lower_kind(workdir, rel);
        let tombstoned = whiteouts.join(rel).is_file();
        if entry.file_type().is_dir() {
            let merged = matches!(lower, Some(Kind::Directory)) && !tombstoned;
            if merged {
                continue;
            }
            if let Some(kind) = lower {
                deletes.push(Change {
                    path: path.clone(),
                    action: Action::Delete,
                    kind: Some(kind),
                });
            }
            mkdirs.push(Change {
                path,
                action: Action::Mkdir,
                kind: None,
            });
        } else {
            if matches!(lower, Some(Kind::Directory)) {
                deletes.push(Change {
                    path: path.clone(),
                    action: Action::Delete,
                    kind: Some(Kind::Directory),
                });
            }
            writes.push(Change {
                path,
                action: Action::Write,
                kind: None,
            });
        }
    }

    for entry in walkdir::WalkDir::new(whiteouts).min_depth(1) {
        let entry = entry.map_err(io_err)?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(whiteouts).map_err(io_err)?;
        // An upper entry means the path was recreated; step one handled it.
        if upper.join(rel).exists() {
            continue;
        }
        // A tombstoned ancestor already deletes this whole subtree.
        if ancestor_tombstoned(whiteouts, rel) {
            continue;
        }
        let Some(kind) = lower_kind(workdir, rel) else {
            continue;
        };
        let Some(path) = rel_to_string(rel) else {
            continue;
        };
        deletes.push(Change {
            path,
            action: Action::Delete,
            kind: Some(kind),
        });
    }

    deletes.sort_by(|a, b| {
        depth(&b.path)
            .cmp(&depth(&a.path))
            .then_with(|| a.path.cmp(&b.path))
    });
    mkdirs.sort_by(|a, b| {
        depth(&a.path)
            .cmp(&depth(&b.path))
            .then_with(|| a.path.cmp(&b.path))
    });
    writes.sort_by(|a, b| a.path.cmp(&b.path));

    let mut changes = deletes;
    changes.extend(mkdirs);
    changes.extend(writes);
    Ok(Plan {
        version: PLAN_VERSION,
        changes,
    })
}

fn io_err(error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

fn rel_to_string(rel: &Path) -> Option<String> {
    let text = rel.to_str()?;
    #[cfg(windows)]
    {
        Some(text.replace('\\', "/"))
    }
    #[cfg(not(windows))]
    {
        Some(text.to_owned())
    }
}

fn depth(path: &str) -> usize {
    path.split('/').count()
}

fn ancestor_tombstoned(whiteouts: &Path, rel: &Path) -> bool {
    let mut current = rel.parent();
    while let Some(path) = current {
        if path.as_os_str().is_empty() {
            break;
        }
        if whiteouts.join(path).is_file() {
            return true;
        }
        current = path.parent();
    }
    false
}

fn lower_kind(workdir: &Path, rel: &Path) -> Option<Kind> {
    let meta = fs::symlink_metadata(workdir.join(rel)).ok()?;
    if meta.is_dir() {
        Some(Kind::Directory)
    } else {
        Some(Kind::File)
    }
}

/// Collect the staged upper file paths (for tests and inspection).
pub fn upper_files(upper: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(upper).min_depth(1) {
        let entry = entry.map_err(io_err)?;
        if entry.file_type().is_file() {
            files.push(entry.path().to_path_buf());
        }
    }
    files.sort();
    Ok(files)
}
