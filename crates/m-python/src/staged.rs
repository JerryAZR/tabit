//! The purpose-built staging overlay. Reads fall through to the host workdir;
//! every mutation lands in a fresh on-disk `upper/` tree, with deletions
//! recorded as zero-byte tombstones in `whiteouts/`. Nothing here writes the
//! host workdir. The final diff is derived later by [`crate::plan`].
//!
//! There is no rename identity: `rename` materializes the source into the
//! upper, renames within the upper, and tombstones the source. The plan sees
//! only creates and deletes. A tombstone at a path (or any ancestor) hides the
//! lower subtree beneath it; an upper directory created over a tombstoned
//! directory therefore does not merge the old lower children back in.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};

/// Per-file staging cap. Reads and writes both honor it.
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Total staged bytes across the upper tree.
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of staged files.
pub const MAX_FILES: usize = 4_096;
/// Maximum entries returned by a single directory listing.
pub const MAX_DIRECTORY_ENTRIES: usize = 10_000;

/// A staging failure, mapped to a Python exception by the adapter.
#[derive(Debug, thiserror::Error)]
pub enum StagedError {
    #[error("no such file or directory")]
    NotFound,
    #[error("not a directory")]
    NotADirectory,
    #[error("is a directory")]
    IsADirectory,
    #[error("file exists")]
    AlreadyExists,
    #[error("permission denied")]
    Permission,
    #[error("directory not empty")]
    DirectoryNotEmpty,
    #[error("invalid argument: {0}")]
    Invalid(String),
    #[error("file exceeds the staging limit")]
    FileTooLarge,
    #[error("staging quota exceeded")]
    QuotaExceeded,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl StagedError {
    fn from_io(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::NotFound => Self::NotFound,
            std::io::ErrorKind::PermissionDenied => Self::Permission,
            std::io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            _ => Self::Io(error),
        }
    }
}

/// A visible entry: the host path to read and its lstat metadata.
struct Entry {
    path: PathBuf,
    meta: fs::Metadata,
}

/// The overlay anchored at a workdir, backed by `upper/` and `whiteouts/`.
pub struct StagedWorkspace {
    workdir: PathBuf,
    upper: PathBuf,
    whiteouts: PathBuf,
    /// Upper file sizes, for exact quota accounting.
    files: HashMap<PathBuf, u64>,
    total_bytes: u64,
}

impl StagedWorkspace {
    /// Create the overlay directories under `state`. The caller guarantees the
    /// state directory is fresh.
    pub fn new(workdir: PathBuf, state: &Path) -> Result<Self, StagedError> {
        let upper = state.join("upper");
        let whiteouts = state.join("whiteouts");
        fs::create_dir_all(&upper)?;
        fs::create_dir_all(&whiteouts)?;
        Ok(Self {
            workdir,
            upper,
            whiteouts,
            files: HashMap::new(),
            total_bytes: 0,
        })
    }

    pub fn upper_root(&self) -> &Path {
        &self.upper
    }

    pub fn whiteouts_root(&self) -> &Path {
        &self.whiteouts
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    fn upper_path(&self, rel: &Path) -> PathBuf {
        self.upper.join(rel)
    }

    fn whiteout_path(&self, rel: &Path) -> PathBuf {
        self.whiteouts.join(rel)
    }

    fn host_path(&self, rel: &Path) -> PathBuf {
        self.workdir.join(rel)
    }

    /// Whether a tombstone at `rel` or any ancestor hides the lower subtree.
    /// Markers are files; parent directories in `whiteouts/` are structure.
    fn whiteout_blocks(&self, rel: &Path) -> bool {
        let mut current = Some(rel);
        while let Some(path) = current {
            if path.as_os_str().is_empty() {
                break;
            }
            if self.whiteout_path(path).is_file() {
                return true;
            }
            current = path.parent();
        }
        false
    }

    /// Whether a strict ancestor carries a tombstone (the path itself is not
    /// checked). Used to decide whether a delete still needs a marker.
    fn ancestor_tombstoned(&self, rel: &Path) -> bool {
        let mut current = rel.parent();
        while let Some(path) = current {
            if path.as_os_str().is_empty() {
                break;
            }
            if self.whiteout_path(path).is_file() {
                return true;
            }
            current = path.parent();
        }
        false
    }

    /// Record a tombstone only when a lower entry is actually visible and not
    /// already hidden by an ancestor. Deleting an upper-only entry (under a
    /// tombstoned ancestor) needs no marker.
    fn tombstone_if_lower(&self, rel: &Path) -> Result<(), StagedError> {
        if self.ancestor_tombstoned(rel) {
            return Ok(());
        }
        if fs::symlink_metadata(self.host_path(rel)).is_ok() {
            self.create_whiteout(rel)?;
        }
        Ok(())
    }

    /// Resolve a workdir-relative path to a visible entry, upper first.
    fn lookup(&self, rel: &Path) -> Result<Entry, StagedError> {
        let upper = self.upper_path(rel);
        if let Ok(meta) = fs::symlink_metadata(&upper) {
            return Ok(Entry { path: upper, meta });
        }
        if self.whiteout_blocks(rel) {
            return Err(StagedError::NotFound);
        }
        let host = self.host_path(rel);
        match fs::symlink_metadata(&host) {
            Ok(meta) => Ok(Entry { path: host, meta }),
            Err(error) => Err(StagedError::from_io(error)),
        }
    }

    /// Read a visible regular file (following symlinks), bounded by the cap.
    pub fn read_bytes(&self, rel: &Path) -> Result<Vec<u8>, StagedError> {
        let entry = self.lookup(rel)?;
        let file_type = entry.meta.file_type();
        if file_type.is_dir() {
            return Err(StagedError::IsADirectory);
        }
        if !file_type.is_file() && !file_type.is_symlink() {
            return Err(StagedError::Permission);
        }
        read_bounded(&entry.path)
    }

    /// lstat-style metadata for a visible path.
    pub fn stat(&self, rel: &Path, follow: bool) -> Result<fs::Metadata, StagedError> {
        let entry = self.lookup(rel)?;
        if follow && entry.meta.file_type().is_symlink() {
            fs::metadata(&entry.path).map_err(StagedError::from_io)
        } else {
            Ok(entry.meta)
        }
    }

    /// Whether a path is visible (exists in the merged view).
    pub fn exists(&self, rel: &Path) -> bool {
        self.lookup(rel).is_ok()
    }

    /// The host path a visible entry reads from (upper first, then lower).
    pub fn visible_path(&self, rel: &Path) -> Option<PathBuf> {
        self.lookup(rel).ok().map(|entry| entry.path)
    }

    /// Merge upper and lower directory entries, hiding tombstoned paths.
    pub fn read_dir(&self, rel: &Path) -> Result<Vec<(String, bool)>, StagedError> {
        let entry = self.lookup(rel)?;
        if !entry.meta.is_dir() {
            return Err(StagedError::NotADirectory);
        }
        let mut names: HashMap<String, bool> = HashMap::new();
        let upper = self.upper_path(rel);
        if upper.is_dir() {
            for child in fs::read_dir(&upper)? {
                let child = child?;
                let Some(name) = child.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let is_dir = child.file_type().map(|t| t.is_dir()).unwrap_or(false);
                names.insert(name, is_dir);
            }
        }
        if !self.whiteout_blocks(rel) {
            let host = self.host_path(rel);
            if host.is_dir() {
                for child in fs::read_dir(&host)? {
                    let child = child?;
                    let Some(name) = child.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    if names.contains_key(&name) {
                        continue;
                    }
                    if self.whiteout_path(&rel.join(&name)).is_file() {
                        continue;
                    }
                    let is_dir = child.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    names.insert(name, is_dir);
                }
            }
        }
        if names.len() > MAX_DIRECTORY_ENTRIES {
            return Err(StagedError::QuotaExceeded);
        }
        let mut sorted: Vec<_> = names.into_iter().collect();
        sorted.sort();
        Ok(sorted)
    }

    /// Create a directory (and parents when requested) in the upper.
    pub fn mkdir(&mut self, rel: &Path, parents: bool, exist_ok: bool) -> Result<(), StagedError> {
        if rel.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        match self.lookup(rel) {
            Ok(entry) => {
                if entry.meta.is_dir() && exist_ok {
                    return Ok(());
                }
                return Err(StagedError::AlreadyExists);
            }
            Err(StagedError::NotFound) => {}
            Err(error) => return Err(error),
        }
        let target = self.upper_path(rel);
        if parents {
            let mut ancestors: Vec<_> = rel.ancestors().collect();
            ancestors.reverse();
            for ancestor in ancestors {
                if ancestor.as_os_str().is_empty() {
                    continue;
                }
                fs::create_dir_all(self.upper_path(ancestor))?;
            }
        } else {
            let parent = rel.parent().unwrap_or(Path::new(""));
            if !parent.as_os_str().is_empty() && !self.upper_path(parent).is_dir() {
                return Err(StagedError::NotFound);
            }
            fs::create_dir(&target)?;
        }
        Ok(())
    }

    /// Delete a file, recording a tombstone when a lower entry exists.
    pub fn unlink(&mut self, rel: &Path) -> Result<(), StagedError> {
        if rel.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        let entry = self.lookup(rel)?;
        if entry.meta.is_dir() {
            return Err(StagedError::IsADirectory);
        }
        let upper = self.upper_path(rel);
        if upper.exists() {
            fs::remove_file(&upper)?;
            self.files.remove(rel);
            self.recount();
        }
        self.tombstone_if_lower(rel)?;
        Ok(())
    }

    /// Remove an empty directory, recording a tombstone.
    pub fn rmdir(&mut self, rel: &Path) -> Result<(), StagedError> {
        if rel.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        let entry = self.lookup(rel)?;
        if !entry.meta.is_dir() {
            return Err(StagedError::NotADirectory);
        }
        if !self.read_dir(rel)?.is_empty() {
            return Err(StagedError::DirectoryNotEmpty);
        }
        self.remove_upper_tree(rel)?;
        self.tombstone_if_lower(rel)?;
        Ok(())
    }

    /// Truncate-write or append bytes to a workdir-relative file.
    pub fn write_bytes(
        &mut self,
        rel: &Path,
        data: &[u8],
        append: bool,
    ) -> Result<(), StagedError> {
        if rel.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        if let Ok(entry) = self.lookup(rel)
            && entry.meta.is_dir()
        {
            return Err(StagedError::IsADirectory);
        }
        let upper_exists = self.upper_path(rel).is_file();
        if append {
            let base = match self.read_bytes(rel) {
                Ok(bytes) => bytes,
                Err(StagedError::NotFound) => Vec::new(),
                Err(error) => return Err(error),
            };
            let new_len = base.len() as u64 + data.len() as u64;
            self.check_quota(rel, new_len)?;
            if !upper_exists {
                self.put_upper(rel, &base, false)?;
            }
            self.put_upper(rel, data, true)?;
        } else {
            self.check_quota(rel, data.len() as u64)?;
            self.put_upper(rel, data, false)?;
        }
        Ok(())
    }

    /// Write bytes at an offset, copying the lower file up first if needed.
    pub fn write_bytes_at(
        &mut self,
        rel: &Path,
        offset: u64,
        data: &[u8],
    ) -> Result<(), StagedError> {
        if rel.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        let current = match self.read_bytes(rel) {
            Ok(bytes) => bytes.len() as u64,
            Err(StagedError::NotFound) => 0,
            Err(error) => return Err(error),
        };
        if !data.is_empty() && offset > current {
            return Err(StagedError::Invalid("write offset past end of file".into()));
        }
        let new_len = current.max(offset + data.len() as u64);
        self.check_quota(rel, new_len)?;
        self.cow_file(rel)?;
        let upper = self.upper_path(rel);
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&upper)?;
        file.seek(std::io::SeekFrom::Start(offset))?;
        file.write_all(data)?;
        file.flush()?;
        self.remove_whiteout(rel);
        let len = fs::metadata(&upper)?.len();
        self.set_file_size(rel, len);
        Ok(())
    }

    /// Prepare a file for `open()`: validate reads, create/truncate writes,
    /// copy-on-write appends. Monty buffers the file itself afterwards.
    pub fn open(&mut self, rel: &Path, mode: monty_types::FileMode) -> Result<(), StagedError> {
        if rel.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        if mode.truncate() {
            if let Ok(entry) = self.lookup(rel)
                && entry.meta.is_dir()
            {
                return Err(StagedError::IsADirectory);
            }
            self.check_quota(rel, 0)?;
            self.put_upper(rel, b"", false)?;
            return Ok(());
        }
        if mode.is_append() || matches!(mode, monty_types::FileMode::ReadUpdate(_)) {
            self.cow_file(rel)?;
            if !self.upper_path(rel).is_file() {
                self.check_quota(rel, 0)?;
                self.put_upper(rel, b"", false)?;
            }
            return Ok(());
        }
        let entry = self.lookup(rel)?;
        if entry.meta.is_dir() {
            return Err(StagedError::IsADirectory);
        }
        if !entry.meta.is_file() && !entry.meta.file_type().is_symlink() {
            return Err(StagedError::Permission);
        }
        Ok(())
    }

    /// Exclusive create (`x`): fail if visible, else create an empty upper file.
    pub fn create_exclusive(&mut self, rel: &Path) -> Result<(), StagedError> {
        if self.exists(rel) {
            return Err(StagedError::AlreadyExists);
        }
        self.check_quota(rel, 0)?;
        self.put_upper(rel, b"", false)?;
        Ok(())
    }

    /// Rename by materializing the source into the upper, renaming within the
    /// upper, and tombstoning the source. The plan sees create + delete only.
    pub fn rename(&mut self, src: &Path, dst: &Path) -> Result<(), StagedError> {
        if src.as_os_str().is_empty() || dst.as_os_str().is_empty() {
            return Err(StagedError::Permission);
        }
        if src == dst {
            return Ok(());
        }
        if dst.starts_with(src) {
            return Err(StagedError::Invalid("cannot rename into itself".into()));
        }
        let source = self.lookup(src)?;
        if source.meta.file_type().is_symlink() {
            return Err(StagedError::Permission);
        }
        let src_is_dir = source.meta.is_dir();
        if !src_is_dir && !source.meta.is_file() {
            return Err(StagedError::Permission);
        }
        let dst_lower_existed = self.host_path(dst).exists();
        if let Ok(dest) = self.lookup(dst) {
            if dest.meta.file_type().is_symlink() {
                return Err(StagedError::Permission);
            }
            match (src_is_dir, dest.meta.is_dir()) {
                (false, true) => return Err(StagedError::IsADirectory),
                (true, false) => return Err(StagedError::AlreadyExists),
                (true, true) => {
                    if !self.read_dir(dst)?.is_empty() {
                        return Err(StagedError::DirectoryNotEmpty);
                    }
                }
                (false, false) => {}
            }
        }
        self.materialize(src)?;
        if let Some(parent) = dst.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(self.upper_path(parent))?;
        }
        let upper_dst = self.upper_path(dst);
        if upper_dst.is_dir() {
            fs::remove_dir_all(&upper_dst)?;
        } else if upper_dst.exists() {
            fs::remove_file(&upper_dst)?;
        }
        fs::rename(self.upper_path(src), &upper_dst)?;
        self.rekey_subtree(src, dst);
        self.tombstone_if_lower(src)?;
        if src_is_dir {
            if dst_lower_existed {
                self.tombstone_if_lower(dst)?;
            }
        } else {
            self.remove_whiteout(dst);
        }
        Ok(())
    }

    // ---- internal helpers -------------------------------------------------

    fn cow_file(&mut self, rel: &Path) -> Result<(), StagedError> {
        if self.upper_path(rel).is_file() {
            return Ok(());
        }
        match self.read_bytes(rel) {
            Ok(bytes) => {
                self.check_quota(rel, bytes.len() as u64)?;
                self.put_upper(rel, &bytes, false)
            }
            Err(StagedError::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn materialize(&mut self, rel: &Path) -> Result<(), StagedError> {
        let entry = self.lookup(rel)?;
        if entry.meta.is_dir() {
            fs::create_dir_all(self.upper_path(rel))?;
            for (name, _) in self.read_dir(rel)? {
                self.materialize(&rel.join(name))?;
            }
            Ok(())
        } else {
            self.cow_file(rel)
        }
    }

    fn put_upper(&mut self, rel: &Path, data: &[u8], append: bool) -> Result<(), StagedError> {
        if let Some(parent) = rel.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(self.upper_path(parent))?;
        }
        let upper = self.upper_path(rel);
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(!append)
            .append(append)
            .open(&upper)?;
        file.write_all(data)?;
        file.flush()?;
        self.remove_whiteout(rel);
        let new_len = fs::metadata(&upper)?.len();
        self.set_file_size(rel, new_len);
        Ok(())
    }

    fn remove_upper_tree(&mut self, rel: &Path) -> Result<(), StagedError> {
        let upper = self.upper_path(rel);
        if upper.is_dir() {
            fs::remove_dir_all(&upper)?;
        } else if upper.exists() {
            fs::remove_file(&upper)?;
        }
        self.files.retain(|path, _| !path.starts_with(rel));
        self.recount();
        Ok(())
    }

    fn create_whiteout(&self, rel: &Path) -> Result<(), StagedError> {
        let marker = self.whiteout_path(rel);
        // A directory being fully tombstoned collapses any child markers: the
        // single file marker hides the whole lower subtree.
        if marker.is_dir() {
            fs::remove_dir_all(&marker)?;
        }
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&marker)?;
        Ok(())
    }

    fn remove_whiteout(&self, rel: &Path) {
        let _ = fs::remove_file(self.whiteout_path(rel));
    }

    fn check_quota(&self, rel: &Path, new_len: u64) -> Result<(), StagedError> {
        if new_len > MAX_FILE_BYTES {
            return Err(StagedError::FileTooLarge);
        }
        let old = self.files.get(rel).copied().unwrap_or(0);
        let is_new = !self.files.contains_key(rel);
        let projected_total = self.total_bytes - old + new_len;
        let projected_count = self.files.len() + usize::from(is_new);
        if projected_total > MAX_TOTAL_BYTES || projected_count > MAX_FILES {
            return Err(StagedError::QuotaExceeded);
        }
        Ok(())
    }

    fn set_file_size(&mut self, rel: &Path, len: u64) {
        let old = self.files.insert(rel.to_path_buf(), len).unwrap_or(0);
        self.total_bytes = self.total_bytes - old + len;
    }

    fn recount(&mut self) {
        self.total_bytes = self.files.values().sum();
    }

    fn rekey_subtree(&mut self, src: &Path, dst: &Path) {
        let moved: Vec<_> = self
            .files
            .iter()
            .filter(|(path, _)| path.starts_with(src))
            .map(|(path, len)| (path.clone(), *len))
            .collect();
        for (path, len) in moved {
            self.files.remove(&path);
            let tail = path.strip_prefix(src).unwrap_or(Path::new(""));
            let new_path = dst.join(tail);
            self.files.insert(new_path, len);
        }
        self.recount();
    }
}

/// Read a host file bounded by the per-file cap.
fn read_bounded(path: &Path) -> Result<Vec<u8>, StagedError> {
    let file = fs::File::open(path).map_err(StagedError::from_io)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(StagedError::Io)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(StagedError::FileTooLarge);
    }
    Ok(bytes)
}
