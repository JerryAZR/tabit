//! The effective final change set, derived from the staged upper tree and its
//! tombstones relative to the host workdir. There is no rename journal: a
//! rename is a delete plus a write/mkdir. The plan is published atomically, so
//! `plan.json` is either absent or complete.
//!
//! Application order is baked in: deletes deepest-first, then directories
//! shallowest-first, then file writes. The core may re-derive it, but the plan
//! is directly applicable as emitted.

use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// The plan format version.
pub const PLAN_VERSION: u32 = 1;

/// What the final state does to a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Write,
    Mkdir,
    Delete,
}

/// The kind of path a delete removes (for display and recursive removal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Directory,
}

/// One final-state change. `path` is workdir-relative, UTF-8, `/`-separated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
}

/// The effective change set for one invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub version: u32,
    pub changes: Vec<Change>,
}

impl Plan {
    /// Derive the final diff from the staged trees and the host workdir.
    pub fn build(workdir: &Path, upper: &Path, whiteouts: &Path) -> std::io::Result<Self> {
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
        Ok(Self {
            version: PLAN_VERSION,
            changes,
        })
    }

    /// Atomically publish the plan into the state directory.
    pub fn publish(&self, state: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(io_err)?;
        let tmp = state.join("plan.json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, state.join("plan.json"))?;
        Ok(())
    }

    /// Read a published plan from the state directory.
    pub fn load(state: &Path) -> std::io::Result<Self> {
        let bytes = fs::read(state.join("plan.json"))?;
        serde_json::from_slice(&bytes).map_err(io_err)
    }
}

fn io_err(error: impl std::fmt::Display) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

fn rel_to_string(rel: &Path) -> Option<String> {
    let text = rel.to_str()?;
    Some(text.replace('\\', "/"))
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
