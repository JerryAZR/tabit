//! Virtual POSIX ↔ host path resolution for the Monty adapter.
//!
//! Monty always hands the host an absolute POSIX path (relative script paths
//! are joined against the virtual cwd before dispatch). This module maps that
//! virtual path to a host path and decides whether it falls under the writable
//! workdir. It is an interpreter boundary, not a filesystem: there is no VFS
//! trait, mount table, or file object here.
//!
//! Linux: the virtual namespace is the host namespace (identity).
//! Windows: `/C:/...` (or the `/C/...` alias) maps to drive `C:\`, and
//! `/UNC/server/share/...` maps to `\\server\share\`. A bare `/foo` with no
//! drive or UNC root is rejected rather than guessed onto the current drive,
//! so a forward-slash UNC spelling can never silently become a local path.

use std::path::{Path, PathBuf};

/// Why a virtual path could not be mapped to a host path.
#[derive(Debug, thiserror::Error)]
pub enum NamespaceError {
    #[error("path must be absolute and POSIX-rooted: {0}")]
    NotAbsolute(String),
    #[error("path has no drive or UNC root: {0}")]
    NoRoot(String),
    #[error("malformed UNC path: {0}")]
    BadUnc(String),
    #[error("unsupported path: {0}")]
    Unsupported(String),
}

/// A resolved virtual path: either under the writable workdir or a read-only
/// host location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// Under the workdir. `relative` is workdir-relative (empty for the root).
    Workdir { host: PathBuf, relative: PathBuf },
    /// Outside the workdir; reads only.
    ReadOnly { host: PathBuf },
}

impl Resolved {
    /// The host path to read, regardless of writability.
    pub fn host(&self) -> &Path {
        match self {
            Self::Workdir { host, .. } | Self::ReadOnly { host } => host,
        }
    }

    /// The workdir-relative path when writable, else `None`.
    pub fn relative(&self) -> Option<&Path> {
        match self {
            Self::Workdir { relative, .. } => Some(relative),
            Self::ReadOnly { .. } => None,
        }
    }
}

/// The virtual↔host mapping anchored at the workdir (the process cwd).
#[derive(Debug, Clone)]
pub struct Namespace {
    workdir_host: PathBuf,
    workdir_virtual: String,
}

impl Namespace {
    /// Anchor at the host workdir, which must already exist. The virtual cwd
    /// is derived from it so relative script paths resolve inside the workdir.
    pub fn new(workdir: &Path) -> Result<Self, NamespaceError> {
        let workdir_host = dunce::canonicalize(workdir).map_err(|error| {
            NamespaceError::Unsupported(format!(
                "cannot canonicalize workdir {}: {error}",
                workdir.display()
            ))
        })?;
        if !workdir_host.is_dir() {
            return Err(NamespaceError::Unsupported(format!(
                "workdir is not a directory: {}",
                workdir_host.display()
            )));
        }
        let workdir_virtual = host_to_virtual(&workdir_host)?;
        Ok(Self {
            workdir_host,
            workdir_virtual,
        })
    }

    pub fn workdir_host(&self) -> &Path {
        &self.workdir_host
    }

    pub fn workdir_virtual(&self) -> &str {
        &self.workdir_virtual
    }

    /// Resolve an absolute virtual path. Containment is decided in virtual
    /// space so Windows case-insensitivity never splits a workdir path.
    pub fn resolve(&self, virtual_path: &str) -> Result<Resolved, NamespaceError> {
        if !virtual_path.starts_with('/') {
            return Err(NamespaceError::NotAbsolute(virtual_path.to_owned()));
        }
        if virtual_path == self.workdir_virtual
            || virtual_path.starts_with(&format!("{}/", self.workdir_virtual))
        {
            let rest = virtual_path[self.workdir_virtual.len()..].trim_start_matches('/');
            let relative = PathBuf::from(rest);
            let host = self.workdir_host.join(&relative);
            return Ok(Resolved::Workdir { host, relative });
        }
        let host = virtual_to_host(virtual_path)?;
        Ok(Resolved::ReadOnly { host })
    }

    /// The virtual path of a child given its parent's virtual path and name.
    pub fn child_virtual(parent: &str, name: &str) -> String {
        if parent == "/" {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        }
    }
}

/// Map a host path to its canonical virtual spelling (inverse of resolve).
fn host_to_virtual(host: &Path) -> Result<String, NamespaceError> {
    #[cfg(windows)]
    {
        let text = host.to_string_lossy();
        // dunce strips the \\?\ verbatim prefix; handle drive and UNC forms.
        if let Some(rest) = text.strip_prefix(r"\\") {
            let mut parts = rest.splitn(3, '\\');
            let server = parts.next().unwrap_or_default();
            let share = parts.next().unwrap_or_default();
            let tail = parts.next().unwrap_or_default();
            if server.is_empty() || share.is_empty() {
                return Err(NamespaceError::BadUnc(text.into_owned()));
            }
            let mut out = format!("/UNC/{server}/{share}");
            if !tail.is_empty() {
                out.push('/');
                out.push_str(&tail.replace('\\', "/"));
            }
            return Ok(out);
        }
        let mut chars = text.chars();
        if let (Some(drive), Some(':')) = (chars.next(), chars.next())
            && drive.is_ascii_alphabetic()
        {
            let drive = drive.to_ascii_uppercase();
            let tail = chars.as_str().trim_start_matches('\\').replace('\\', "/");
            return if tail.is_empty() {
                Ok(format!("/{drive}:"))
            } else {
                Ok(format!("/{drive}:/{tail}"))
            };
        }
        Err(NamespaceError::Unsupported(text.into_owned()))
    }
    #[cfg(not(windows))]
    {
        let text = host.to_string_lossy();
        if !text.starts_with('/') {
            return Err(NamespaceError::NotAbsolute(text.into_owned()));
        }
        Ok(text.into_owned())
    }
}

/// Map an absolute virtual path to a host path (read-only locations).
fn virtual_to_host(virtual_path: &str) -> Result<PathBuf, NamespaceError> {
    #[cfg(windows)]
    {
        let rest = virtual_path.trim_start_matches('/');
        let mut segments = rest.split('/');
        let first = segments.next().unwrap_or_default();
        // UNC: /UNC/server/share/...
        if first == "UNC" {
            let server = segments.next().unwrap_or_default();
            let share = segments.next().unwrap_or_default();
            if server.is_empty() || share.is_empty() || server == "." || server == ".." {
                return Err(NamespaceError::BadUnc(virtual_path.to_owned()));
            }
            let tail = segments.collect::<Vec<_>>().join("\\");
            let mut out = format!(r"\\{server}\{share}");
            if !tail.is_empty() {
                out.push('\\');
                out.push_str(&tail);
            }
            return Ok(PathBuf::from(out));
        }
        // Drive with colon: /C:/... ; or single-letter alias: /C/...
        let drive = if let Some(letter) = first.strip_suffix(':') {
            letter
        } else if first.len() == 1 {
            first
        } else {
            return Err(NamespaceError::NoRoot(virtual_path.to_owned()));
        };
        let Some(ch) = drive.chars().next() else {
            return Err(NamespaceError::NoRoot(virtual_path.to_owned()));
        };
        if drive.chars().count() != 1 || !ch.is_ascii_alphabetic() {
            return Err(NamespaceError::NoRoot(virtual_path.to_owned()));
        }
        let drive = ch.to_ascii_uppercase();
        let tail = segments.collect::<Vec<_>>().join("\\");
        let mut out = format!("{drive}:\\");
        out.push_str(&tail);
        Ok(PathBuf::from(out))
    }
    #[cfg(not(windows))]
    {
        Ok(PathBuf::from(virtual_path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn linux_identity_and_workdir_containment() {
        let dir = tempfile::tempdir().unwrap();
        let ns = Namespace::new(dir.path()).unwrap();
        let root = ns.workdir_virtual().to_owned();
        assert!(root.starts_with('/'));
        let child = format!("{root}/sub/file.txt");
        match ns.resolve(&child).unwrap() {
            Resolved::Workdir { relative, .. } => {
                assert_eq!(relative, Path::new("sub/file.txt"));
            }
            other => panic!("expected workdir, got {other:?}"),
        }
        assert_eq!(ns.resolve(&root).unwrap().relative(), Some(Path::new("")));
        assert!(matches!(
            ns.resolve("/etc/hostname").unwrap(),
            Resolved::ReadOnly { .. }
        ));
        assert!(ns.resolve("relative").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_workdir_containment() {
        let dir = tempfile::tempdir().unwrap();
        let ns = Namespace::new(dir.path()).unwrap();
        let root = ns.workdir_virtual().to_owned();
        assert!(root.starts_with('/'));
        let child = format!("{root}/sub/file.txt");
        match ns.resolve(&child).unwrap() {
            Resolved::Workdir { relative, .. } => {
                assert_eq!(relative, Path::new("sub/file.txt"));
            }
            other => panic!("expected workdir, got {other:?}"),
        }
        assert!(matches!(
            ns.resolve("/D:/elsewhere").unwrap(),
            Resolved::ReadOnly { .. }
        ));
        assert!(ns.resolve("/bare/path").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_and_unc_mapping() {
        assert_eq!(
            virtual_to_host("/C:/Users/me").unwrap(),
            Path::new(r"C:\Users\me")
        );
        assert_eq!(
            virtual_to_host("/C/Users/me").unwrap(),
            Path::new(r"C:\Users\me")
        );
        assert_eq!(virtual_to_host("/D:/x").unwrap(), Path::new(r"D:\x"));
        assert_eq!(
            virtual_to_host("/UNC/server/share/file").unwrap(),
            Path::new(r"\\server\share\file")
        );
        assert!(virtual_to_host("/bare/path").is_err());
        assert!(virtual_to_host("/UNC/server").is_err());
        assert_eq!(
            host_to_virtual(Path::new(r"C:\Users\me")).unwrap(),
            "/C:/Users/me"
        );
        assert_eq!(
            host_to_virtual(Path::new(r"\\server\share\proj")).unwrap(),
            "/UNC/server/share/proj"
        );
    }
}
