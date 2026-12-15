//! The invocation-local workspace overlay.
//!
//! [`Workspace`] owns a fresh memory upper layer over the host workspace. The
//! guest uses absolute POSIX paths (`/src/main.py`), while authorization and
//! application use paths below the canonical host root. The overlay never
//! writes through to that root: a successful run must first be consumed with
//! [`Workspace::into_change_set`], authorized through
//! [`ChangeSet::authorization_paths`](crate::changes::ChangeSet::authorization_paths),
//! and only then applied.
//!
//! Successful renames are journaled because upper entries and whiteouts alone
//! cannot distinguish a move from an unrelated create/delete pair. Callers
//! using the overlay directly must call [`Workspace::record_rename`] after
//! each successful rename; [`Workspace::rename`] is the convenience operation
//! that does both. Failed renames must not be recorded.

use std::fmt;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use tokio::runtime::Handle;
use virtual_fs::{FileSystem as _, FsError, OverlayFileSystem, host_fs, mem_fs};

use crate::changes::ChangeSet;

/// The concrete filesystem exposed to the Monty adapter.
// virtual-fs 0.706's second `OverlayFileSystem` parameter is a
// `FileSystems` collection, not one filesystem; a one-element array is the
// concrete single-lower-layer collection.
pub(crate) type Overlay = OverlayFileSystem<mem_fs::FileSystem, [host_fs::FileSystem; 1]>;

/// An external workspace or staging error, with the affected operation in its
/// message. There is deliberately no silent fallback to another host root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceError {
    message: String,
}

impl WorkspaceError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkspaceError {}

impl From<std::io::Error> for WorkspaceError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<virtual_fs::FsError> for WorkspaceError {
    fn from(error: virtual_fs::FsError) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenameRecord {
    pub(crate) from: PathBuf,
    pub(crate) to: PathBuf,
}

/// A host lower layer, a fresh memory upper layer, and the successful rename
/// journal needed to derive effective moves.
pub(crate) struct Workspace {
    host_root: PathBuf,
    overlay: Overlay,
    pub(crate) renames: Vec<RenameRecord>,
}

impl Workspace {
    /// Root a new overlay at `host_root`. The root must already exist; it is
    /// canonicalized once so every authorization path has the same host base.
    pub(crate) fn new(
        host_root: impl Into<PathBuf>,
        handle: Handle,
    ) -> Result<Self, WorkspaceError> {
        let requested = host_root.into();
        let host_root = host_fs::canonicalize(&requested).map_err(|error| {
            WorkspaceError::new(format!(
                "cannot canonicalize workspace root {}: {error}",
                requested.display()
            ))
        })?;
        if !host_root.is_dir() {
            return Err(WorkspaceError::new(format!(
                "workspace root is not a directory: {}",
                host_root.display()
            )));
        }
        let lower = host_fs::FileSystem::new(handle, host_root.clone())?;
        Ok(Self {
            host_root,
            overlay: OverlayFileSystem::new(mem_fs::FileSystem::default(), [lower]),
            renames: Vec::new(),
        })
    }

    /// The guest-facing overlay. All ordinary guest mutations stay in its
    /// memory primary; the lower host filesystem is read-only by construction
    /// of the adapter.
    pub(crate) fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    pub(crate) fn host_root(&self) -> &Path {
        &self.host_root
    }

    /// Map one absolute, traversal-free guest path into the host workspace.
    /// `/` maps to the root itself. Relative paths, parent components, and
    /// platform prefixes are rejected rather than interpreted against process
    /// cwd or allowed to escape the workspace.
    pub(crate) fn host_path(&self, virtual_path: &Path) -> Result<PathBuf, WorkspaceError> {
        let virtual_path = normalize_virtual(virtual_path)?;
        let relative = virtual_path.strip_prefix("/").map_err(|_| {
            WorkspaceError::new(format!(
                "guest path lost its POSIX root: {}",
                virtual_path.display()
            ))
        })?;
        Ok(self.host_root.join(relative))
    }

    /// Rename through the overlay and journal the operation only on success.
    #[cfg(test)]
    pub(crate) async fn rename(&mut self, from: &Path, to: &Path) -> Result<(), WorkspaceError> {
        let from = normalize_virtual(from)?;
        let to = normalize_virtual(to)?;
        self.overlay.rename(&from, &to).await?;
        self.renames.push(RenameRecord { from, to });
        Ok(())
    }

    /// Record a rename already completed successfully by the runtime adapter.
    /// This is needed when the adapter supplies directory-rename behavior that
    /// `virtual-fs`'s overlay does not implement itself.
    pub(crate) fn record_rename(&mut self, from: &Path, to: &Path) -> Result<(), WorkspaceError> {
        self.renames.push(RenameRecord {
            from: normalize_virtual(from)?,
            to: normalize_virtual(to)?,
        });
        Ok(())
    }

    /// Consume this invocation's staging state and derive only effective host
    /// changes. No host mutation occurs during planning.
    pub(crate) async fn into_change_set(self) -> Result<ChangeSet, WorkspaceError> {
        crate::changes::plan(self).await
    }
}

/// List the overlay's effective directory children. OverlayFS 0.706 asks
/// every lower layer to `read_dir` even when an upper directory replaces a
/// lower regular file (or sits below such a replacement); HostFS then
/// surfaces UnknownError. In that precise replacement case the upper listing is authoritative and only its whiteout
/// markers need filtering.
pub(crate) fn effective_read_dir(
    overlay: &Overlay,
    path: &Path,
) -> Result<virtual_fs::ReadDir, FsError> {
    let upper_replaces_non_directory = overlay
        .primary()
        .metadata(path)
        .is_ok_and(|metadata| metadata.is_dir())
        && path.ancestors().any(|ancestor| {
            overlay.secondaries()[0]
                .symlink_metadata(ancestor)
                .is_ok_and(|metadata| !metadata.is_dir())
        });
    if upper_replaces_non_directory {
        let mut entries = Vec::new();
        for entry in overlay.primary().read_dir(path)? {
            let entry = entry?;
            if entry.is_white_out().is_none() {
                entries.push(entry);
            }
        }
        Ok(virtual_fs::ReadDir::new(entries))
    } else {
        overlay.read_dir(path)
    }
}

/// Map a virtual path for host I/O without crossing a host link. Every
/// existing ancestor must be an ordinary directory entry. `follow_final`
/// also rejects a final Unix symlink for operations that would follow it;
/// snapshot and unlink operations pass `false` so they can inspect or remove
/// the link itself. Windows reparse points (including directory junctions,
/// which `FileType::is_symlink` does not report) are rejected in every
/// component, including the final one.
pub(crate) fn checked_host_io_path(
    root: &Path,
    virtual_path: &Path,
    follow_final: bool,
) -> Result<PathBuf, WorkspaceError> {
    let relative = virtual_path.strip_prefix("/").map_err(|_| {
        WorkspaceError::new(format!(
            "host I/O path lost its POSIX root: {}",
            virtual_path.display()
        ))
    })?;
    if relative.components().any(|component| {
        matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    }) {
        return Err(WorkspaceError::new(format!(
            "host I/O path is not workspace-relative: {}",
            virtual_path.display()
        )));
    }

    let components = relative.components().collect::<Vec<_>>();
    let component_count = components.len();
    let host_path = root.join(relative);
    let mut current = root.to_path_buf();
    for (index, component) in components.into_iter().enumerate() {
        current.push(component.as_os_str());
        let final_component = index + 1 == component_count;
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if host_link_escape(&metadata, final_component, follow_final) {
                    return Err(WorkspaceError::new(format!(
                        "host access through a symlink or reparse point is unsupported: {}",
                        current.display()
                    )));
                }
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                break;
            }
            Err(error) => {
                return Err(WorkspaceError::new(format!(
                    "cannot inspect host path component {}: {error}",
                    current.display()
                )));
            }
        }
    }
    Ok(host_path)
}

#[cfg(windows)]
fn host_link_escape(metadata: &std::fs::Metadata, _final: bool, _follow_final: bool) -> bool {
    use std::os::windows::fs::MetadataExt as _;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn host_link_escape(
    metadata: &std::fs::Metadata,
    final_component: bool,
    follow_final: bool,
) -> bool {
    metadata.file_type().is_symlink() && (!final_component || follow_final)
}

/// Normalize virtual-fs paths without relying on Windows' definition of
/// `Path::is_absolute` (a rooted `/x` path has no Windows drive prefix).
pub(crate) fn normalize_virtual(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(WorkspaceError::new(format!(
            "guest path must be absolute and POSIX-rooted: {}",
            path.display()
        )));
    }
    let mut normalized = PathBuf::from("/");
    for component in components {
        match component {
            Component::Normal(part) => {
                #[cfg(windows)]
                if part.to_string_lossy().contains(':') {
                    return Err(WorkspaceError::new(format!(
                        "guest path contains a Windows drive component: {}",
                        path.display()
                    )));
                }
                normalized.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) | Component::RootDir => {
                return Err(WorkspaceError::new(format!(
                    "guest path contains a forbidden component: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::Workspace;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tabit-python-workspace-{label}-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn maps_posix_paths_to_the_host_root_and_rejects_escape() {
        let temp = TempDir::new("mapping");
        let workspace = Workspace::new(&temp.0, tokio::runtime::Handle::current()).unwrap();

        assert_eq!(workspace.host_path(Path::new("/")).unwrap(), temp.0);
        assert_eq!(
            workspace.host_path(Path::new("/a/b.txt")).unwrap(),
            temp.0.join("a").join("b.txt")
        );
        assert!(workspace.host_path(Path::new("relative")).is_err());
        assert!(workspace.host_path(Path::new("/../escape")).is_err());
        #[cfg(windows)]
        {
            assert!(workspace.host_path(Path::new("/C:/escape.txt")).is_err());
            assert!(
                workspace
                    .host_path(Path::new("/safe/C:/escape.txt"))
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn failed_rename_is_not_journaled() {
        let temp = TempDir::new("failed-rename");
        let mut workspace = Workspace::new(&temp.0, tokio::runtime::Handle::current()).unwrap();

        assert!(
            workspace
                .rename(Path::new("/missing"), Path::new("/target"))
                .await
                .is_err()
        );
        assert!(workspace.renames.is_empty());
    }
}
