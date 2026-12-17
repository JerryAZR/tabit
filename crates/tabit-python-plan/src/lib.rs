#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::panic_in_result_fn,
        clippy::unwrap_used,
        clippy::unreachable
    )
)]
//! The `m-python` worker's effective change-set contract: `plan.json` is the
//! final-state diff relative to the workdir (never an operation history, and
//! no rename identity: a rename is a delete plus a write/mkdir). Both the
//! worker (writer) and the core tool (reader/applier) share these types so
//! the contract has one definition.
//!
//! `path` is workdir-relative, UTF-8, `/`-separated, normalized. `write`
//! content is read from `state/upper/<path>`. `mkdir` names new directories
//! not implied by a child write. `delete` removes a file or a directory
//! (recursively for directories), with `kind` required there and absent
//! elsewhere. The plan is published atomically, so its presence means the
//! file is complete.

use std::{fs, path::Path};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
}

/// The effective change set for one invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub version: u32,
    pub changes: Vec<Change>,
}

impl Plan {
    /// Atomically publish the plan into the state directory.
    pub fn publish(&self, state: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(self)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let tmp = state.join("plan.json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(&tmp, state.join("plan.json"))?;
        Ok(())
    }

    /// Read a published plan from the state directory.
    pub fn load(state: &Path) -> std::io::Result<Self> {
        let bytes = fs::read(state.join("plan.json"))?;
        serde_json::from_slice(&bytes).map_err(|error| std::io::Error::other(error.to_string()))
    }

    /// Validate the wire contract before anything is authorized or applied:
    /// a supported version, safe relative paths, and the action/kind pairing.
    /// A delete names its kind; write and mkdir never carry one.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != PLAN_VERSION {
            return Err(format!(
                "unsupported plan version {} (expected {PLAN_VERSION})",
                self.version
            ));
        }
        for change in &self.changes {
            validate_path(&change.path)?;
            match change.action {
                Action::Delete => {
                    if change.kind.is_none() {
                        return Err(format!("delete `{}` has no kind", change.path));
                    }
                }
                Action::Write | Action::Mkdir => {
                    if change.kind.is_some() {
                        return Err(format!(
                            "{} `{}` must not carry a kind",
                            match change.action {
                                Action::Write => "write",
                                Action::Mkdir => "mkdir",
                                Action::Delete => "delete",
                            },
                            change.path
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// A plan path is a normalized relative `/`-separated path: no absolute
/// root, drive/host prefix, empty component, `.`, or `..`; no backslash or
/// NUL. Duplicate paths across actions are legal (a delete followed by an
/// mkdir/write replacing a kind is how the final diff records replacement).
fn validate_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("plan path is empty".to_string());
    }
    if path.contains('\0') {
        return Err(format!("plan path contains NUL: {path:?}"));
    }
    if path.contains('\\') {
        return Err(format!("plan path uses a backslash: {path:?}"));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(format!("plan path is not workdir-relative: {path:?}"));
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(format!("plan path is not normalized: {path:?}"));
        }
        #[cfg(windows)]
        if component.contains(':') {
            return Err(format!(
                "plan path contains a drive or stream separator: {path:?}"
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::path::Component;
        if Path::new(path)
            .components()
            .any(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
        {
            return Err(format!("plan path is not workdir-relative: {path:?}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, action: Action, kind: Option<Kind>) -> Change {
        Change {
            path: path.to_string(),
            action,
            kind,
        }
    }

    #[test]
    fn round_trips_the_effective_diff() {
        let plan = Plan {
            version: PLAN_VERSION,
            changes: vec![
                change("old.txt", Action::Delete, Some(Kind::File)),
                change("empty", Action::Mkdir, None),
                change("src/new.py", Action::Write, None),
            ],
        };
        plan.validate().expect("valid plan");
        let json = serde_json::to_value(&plan).expect("serialize");
        assert_eq!(json["version"], 1);
        assert_eq!(json["changes"][0]["action"], "delete");
        assert_eq!(json["changes"][0]["kind"], "file");
        assert!(json["changes"][1].get("kind").is_none());
        assert_eq!(serde_json::from_value::<Plan>(json).expect("parse"), plan);
    }

    #[test]
    fn rejects_unsafe_paths_and_inconsistent_kinds() {
        let bad = [
            change("", Action::Write, None),
            change("/abs", Action::Write, None),
            change("../escape", Action::Write, None),
            change("a/../b", Action::Write, None),
            change("a/./b", Action::Write, None),
            change("a//b", Action::Write, None),
            change("a/", Action::Write, None),
            change("a\\b", Action::Write, None),
            change("nul\0", Action::Write, None),
        ];
        for item in bad {
            let plan = Plan {
                version: PLAN_VERSION,
                changes: vec![item.clone()],
            };
            assert!(plan.validate().is_err(), "must reject {item:?}");
        }
        // delete requires a kind; write/mkdir forbid one.
        for item in [
            change("x", Action::Delete, None),
            change("x", Action::Write, Some(Kind::File)),
            change("x", Action::Mkdir, Some(Kind::Directory)),
        ] {
            let plan = Plan {
                version: PLAN_VERSION,
                changes: vec![item.clone()],
            };
            assert!(plan.validate().is_err(), "must reject {item:?}");
        }
        // Duplicate paths across actions are legal (replacement diff).
        let replace = Plan {
            version: PLAN_VERSION,
            changes: vec![
                change("x", Action::Delete, Some(Kind::Directory)),
                change("x", Action::Write, None),
            ],
        };
        replace.validate().expect("replacement is valid");
    }

    #[test]
    fn rejects_an_unsupported_version() {
        let plan = Plan {
            version: 99,
            changes: Vec::new(),
        };
        assert!(plan.validate().is_err());
    }
}
