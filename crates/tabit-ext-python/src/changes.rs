//! Effective change planning, batch authorization, and host application.
//!
//! Planning reads only the memory upper, its whiteouts, and host subtrees
//! touched by those entries or by the rename journal. It does not walk or hash
//! the whole workspace. Identical writes and create-then-delete sequences
//! disappear, rename chains coalesce, and round trips cancel. A directory move
//! is planned from its complete effective destination view, so lower-layer
//! directories merge and whiteouted destination children are removed.
//!
//! [`ChangeSet::authorization_paths`] is the single, host-path authorization
//! batch. Paths are sorted and deduplicated; deleting or moving a directory
//! includes every affected descendant. [`ChangeSet::apply`] consumes decisions
//! in exactly that order. Every path associated with a move must be allowed or
//! none of that move's operations run; other approved units remain independent.
//!
//! Approved host operations are ordered by destination preparation,
//! destination materialization, ordinary replacement preparation, ordinary
//! creates/writes, then final deletion. Directories and writes go
//! shallowest-first and removals deepest-first. Thus a move's destination is
//! complete before its source is removed. Application is not transactional and
//! assumes a single workspace writer; there are no hashes, conflict checks, or
//! durable overlay state.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use tabit_ext_sdk::ModificationDecision;
use tokio::io::AsyncReadExt;
use virtual_fs::{FileSystem as _, FsError};

use crate::workspace::{
    Overlay, Workspace, WorkspaceError, checked_host_io_path, effective_read_dir,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EntryKind {
    File,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum WriteKind {
    Create,
    Modify,
}

/// A model/report-facing description of one independent authorization unit.
/// File contents stay internal to the change set.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EffectiveChange {
    Write {
        path: PathBuf,
        kind: WriteKind,
    },
    CreateDirectory {
        path: PathBuf,
    },
    Delete {
        path: PathBuf,
        kind: EntryKind,
    },
    Move {
        from: PathBuf,
        to: PathBuf,
        kind: EntryKind,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeniedChange {
    pub(crate) change: EffectiveChange,
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ApplyReport {
    pub(crate) applied: Vec<EffectiveChange>,
    pub(crate) denied: Vec<DeniedChange>,
    /// Cancellation stopped application before an operation began.
    pub(crate) cancelled: bool,
    /// Virtual paths of host operations that actually completed, in execution
    /// order. A path appears once per completed operation, including repeated
    /// paths in different phases.
    pub(crate) completed_operations: Vec<PathBuf>,
    /// Authorized high-level units that did not run to completion. A unit is
    /// never listed in both `applied` and `incomplete`.
    pub(crate) incomplete: Vec<EffectiveChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    File {
        data: Vec<u8>,
        executable: Option<bool>,
    },
    Directory,
    Symlink {
        target: PathBuf,
    },
}

impl Node {
    fn entry_kind(&self) -> EntryKind {
        match self {
            Self::Directory => EntryKind::Directory,
            Self::File { .. } | Self::Symlink { .. } => EntryKind::File,
        }
    }

    fn same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::File { .. }, Self::File { .. })
                | (Self::Directory, Self::Directory)
                | (Self::Symlink { .. }, Self::Symlink { .. })
        )
    }
}

type Snapshot = BTreeMap<PathBuf, Node>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpperKind {
    File,
    Directory,
    Symlink,
    Whiteout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    PrepareDestination,
    MaterializeDestination,
    PrepareWrite,
    Write,
    Delete,
}

#[derive(Debug, Clone)]
enum OperationKind {
    MakeDirectory,
    Rename {
        destination: PathBuf,
    },
    Write {
        data: Vec<u8>,
        executable: Option<bool>,
    },
    Remove(EntryKind),
}

#[derive(Debug, Clone)]
struct Operation {
    phase: Phase,
    path: PathBuf,
    kind: OperationKind,
}

impl Operation {
    fn remove(phase: Phase, path: PathBuf, node: &Node) -> Self {
        Self {
            phase,
            path,
            kind: OperationKind::Remove(node.entry_kind()),
        }
    }
}

#[derive(Debug)]
struct Unit {
    change: EffectiveChange,
    request_paths: BTreeSet<PathBuf>,
    /// Final roots supplied by this unit, including subordinated child moves.
    destination_roots: BTreeSet<PathBuf>,
    operations: Vec<Operation>,
}

impl Unit {
    fn new(change: EffectiveChange, path: PathBuf) -> Self {
        Self {
            change,
            request_paths: BTreeSet::from([path]),
            destination_roots: BTreeSet::new(),
            operations: Vec::new(),
        }
    }

    fn request_snapshot(&mut self, snapshot: &Snapshot) {
        self.request_paths.extend(snapshot.keys().cloned());
    }

    fn remove_snapshot(&mut self, phase: Phase, snapshot: &Snapshot) {
        self.request_snapshot(snapshot);
        self.operations.extend(
            snapshot
                .iter()
                .map(|(path, node)| Operation::remove(phase, path.clone(), node)),
        );
    }
}

/// Fold implicit parent creation into the unit that needs it. Besides making
/// denial cover every created location, this handles a file-to-directory
/// parent replacement without creating an independent, misleading empty-dir
/// change for a directory that has children.
fn plan_parent_directories(
    unit: &mut Unit,
    host_root: &Path,
    child: &Path,
    remove_phase: Phase,
    create_phase: Phase,
) -> Result<(), WorkspaceError> {
    let mut parents = child
        .ancestors()
        .skip(1)
        .filter(|path| *path != Path::new("/"))
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    parents.reverse();
    for parent in parents {
        let initial = host_snapshot(host_root, &parent, false, SnapshotContents::None)?;
        match initial.as_ref().and_then(|tree| tree.get(&parent)) {
            Some(Node::Directory) => {}
            initial_node => {
                unit.request_paths.insert(parent.clone());
                if let Some(node) = initial_node {
                    unit.operations
                        .push(Operation::remove(remove_phase, parent.clone(), node));
                }
                unit.operations.push(Operation {
                    phase: create_phase,
                    path: parent,
                    kind: OperationKind::MakeDirectory,
                });
            }
        }
    }
    Ok(())
}

/// An authorized-or-deniable effective diff. Constructed only by consuming a
/// [`Workspace`]; applying an empty decision list to a nonempty set is an error
/// and never falls back to approval.
#[derive(Debug)]
pub(crate) struct ChangeSet {
    host_root: PathBuf,
    changes: Vec<EffectiveChange>,
    authorization_paths: Vec<PathBuf>,
    unit_decisions: Vec<Vec<usize>>,
    units: Vec<Unit>,
}

impl ChangeSet {
    pub(crate) fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    pub(crate) fn changes(&self) -> &[EffectiveChange] {
        &self.changes
    }

    /// The one ordered host-path batch for `Ctx::authorize_modifications`.
    pub(crate) fn authorization_paths(&self) -> &[PathBuf] {
        &self.authorization_paths
    }

    /// Apply allowed units directly to the host without cancellation.
    /// Decision-count mismatches are rejected before any write. A denial of
    /// any source or destination path denies the whole corresponding move,
    /// without vetoing unrelated units.
    #[cfg(test)]
    pub(crate) fn apply(
        self,
        decisions: Vec<ModificationDecision>,
    ) -> Result<ApplyReport, WorkspaceError> {
        self.apply_with_cancellation(decisions, || false)
    }

    /// Apply allowed units, polling before every host operation. Once the
    /// callback returns `true`, no further host operations run and no rollback
    /// is attempted. Only units whose remaining operations all completed are
    /// reported as applied; partially run or untouched authorized units are
    /// reported as incomplete.
    pub(crate) fn apply_with_cancellation(
        self,
        decisions: Vec<ModificationDecision>,
        mut is_cancelled: impl FnMut() -> bool,
    ) -> Result<ApplyReport, WorkspaceError> {
        if decisions.len() != self.authorization_paths.len() {
            return Err(WorkspaceError::new(format!(
                "modification decision count mismatch: {} paths, {} decisions",
                self.authorization_paths.len(),
                decisions.len()
            )));
        }

        let mut allowed = Vec::with_capacity(self.units.len());
        let mut report = ApplyReport::default();
        for (unit, indices) in self.units.iter().zip(&self.unit_decisions) {
            let mut denial = None;
            for index in indices {
                match decisions.get(*index).ok_or_else(|| {
                    WorkspaceError::new("modification decision index escaped its batch")
                })? {
                    ModificationDecision::Allow => {}
                    ModificationDecision::Deny { reason } => {
                        denial = Some(reason.clone());
                        break;
                    }
                }
            }
            if let Some(reason) = denial {
                allowed.push(false);
                report.denied.push(DeniedChange {
                    change: unit.change.clone(),
                    reason,
                });
            } else {
                allowed.push(true);
            }
        }

        let mut operations = self
            .units
            .iter()
            .zip(&allowed)
            .enumerate()
            .filter(|(_, (_, allowed))| **allowed)
            .flat_map(|(index, (unit, _))| {
                unit.operations
                    .iter()
                    .cloned()
                    .map(move |operation| (index, operation))
            })
            .collect::<Vec<_>>();
        // A move destination can also be another approved move's source (a
        // swap is the simplest example). Cleanup of that old source is
        // delegated to the destination unit, whether it prepares a removal or
        // overwrites the same entry kind. Never delete inside the final tree.
        let destination_units = self
            .units
            .iter()
            .zip(&allowed)
            .enumerate()
            .filter(|(_, (_, allowed))| **allowed)
            .map(|(index, (unit, _))| (index, &unit.destination_roots))
            .collect::<Vec<_>>();
        let mut dependencies = BTreeMap::<usize, BTreeSet<usize>>::new();
        operations.retain(|(unit, operation)| {
            if !matches!(operation.kind, OperationKind::Remove(_))
                || !matches!(operation.phase, Phase::PrepareWrite | Phase::Delete)
            {
                return true;
            }
            let mut delegated = false;
            for (destination, roots) in &destination_units {
                if roots.iter().any(|root| is_within(&operation.path, root)) {
                    dependencies.entry(*unit).or_default().insert(*destination);
                    delegated = true;
                }
            }
            !delegated
        });
        operations.sort_by(|(_, left), (_, right)| {
            left.phase.cmp(&right.phase).then_with(|| {
                let left_depth = left.path.components().count();
                let right_depth = right.path.components().count();
                match left.phase {
                    Phase::PrepareDestination | Phase::PrepareWrite | Phase::Delete => right_depth
                        .cmp(&left_depth)
                        .then_with(|| left.path.cmp(&right.path)),
                    Phase::MaterializeDestination | Phase::Write => left_depth
                        .cmp(&right_depth)
                        .then_with(|| left.path.cmp(&right.path)),
                }
            })
        });

        let mut required = BTreeMap::<usize, usize>::new();
        for (unit, _) in &operations {
            *required.entry(*unit).or_default() += 1;
        }
        let mut completed = BTreeMap::<usize, usize>::new();
        for (unit, operation) in operations {
            if is_cancelled() {
                report.cancelled = true;
                break;
            }
            let completed_path = operation.path.clone();
            apply_operation(&self.host_root, operation)?;
            report.completed_operations.push(completed_path);
            *completed.entry(unit).or_default() += 1;
        }
        // The final operation can finish after cancellation fires. There is
        // no following iteration to observe it, but the caller still owes the
        // user a completed-write warning instead of a discarded normal result.
        // The final operation can finish after cancellation fires. There is
        // no following iteration to observe it, but the caller still owes the
        // user a completed-write warning instead of a discarded normal result.
        if is_cancelled() {
            report.cancelled = true;
        }

        let own_complete = self
            .units
            .iter()
            .zip(&allowed)
            .enumerate()
            .filter(|(_, (_, allowed))| **allowed)
            .map(|(index, _)| {
                let completed = completed.get(&index).copied().unwrap_or_default();
                let required = required.get(&index).copied().unwrap_or_default();
                (index, completed == required)
            })
            .collect::<BTreeMap<_, _>>();
        let mut complete = own_complete.clone();
        loop {
            let previous = complete.clone();
            for (index, own) in &own_complete {
                let dependencies_complete = dependencies
                    .get(index)
                    .into_iter()
                    .flatten()
                    .all(|dependency| complete.get(dependency).copied().unwrap_or_default());
                complete.insert(*index, *own && dependencies_complete);
            }
            if complete == previous {
                break;
            }
        }

        for (index, (unit, allowed)) in self.units.iter().zip(allowed).enumerate() {
            if !allowed {
                continue;
            }
            if complete.get(&index).copied().unwrap_or_default() {
                report.applied.push(unit.change.clone());
            } else {
                report.incomplete.push(unit.change.clone());
            }
        }
        Ok(report)
    }
}

pub(crate) async fn plan(workspace: Workspace) -> Result<ChangeSet, WorkspaceError> {
    let upper = collect_upper(workspace.overlay())?;
    let moves = effective_moves(&workspace).await?;
    let mut units = Vec::new();

    for (path, upper_kind) in &upper {
        if moves.iter().any(|(to, _)| is_within(path, to)) {
            continue;
        }
        if *upper_kind == UpperKind::Whiteout && moves.iter().any(|(_, from)| is_within(path, from))
        {
            continue;
        }

        match upper_kind {
            UpperKind::Whiteout => {
                if let Some(initial) =
                    host_snapshot(workspace.host_root(), path, true, SnapshotContents::None)?
                {
                    let mut unit = Unit::new(
                        EffectiveChange::Delete {
                            path: path.clone(),
                            kind: initial
                                .get(path)
                                .map(Node::entry_kind)
                                .unwrap_or(EntryKind::File),
                        },
                        path.clone(),
                    );
                    unit.remove_snapshot(Phase::Delete, &initial);
                    units.push(unit);
                }
            }
            UpperKind::File => {
                let data = read_virtual_file(workspace.overlay(), path).await?;
                let initial =
                    host_snapshot(workspace.host_root(), path, true, SnapshotContents::None)?;
                if matches!(
                    initial.as_ref().and_then(|tree| tree.get(path)),
                    Some(Node::File { .. })
                ) && host_file_matches(workspace.host_root(), path, &data)?
                {
                    continue;
                }

                let initial_root = initial.as_ref().and_then(|tree| tree.get(path));
                let executable = match initial_root {
                    Some(Node::File { executable, .. }) => *executable,
                    _ => None,
                };
                let mut unit = Unit::new(
                    EffectiveChange::Write {
                        path: path.clone(),
                        kind: if initial_root.is_some() {
                            WriteKind::Modify
                        } else {
                            WriteKind::Create
                        },
                    },
                    path.clone(),
                );
                plan_parent_directories(
                    &mut unit,
                    workspace.host_root(),
                    path,
                    Phase::PrepareWrite,
                    Phase::Write,
                )?;
                if let Some(initial) = initial
                    && !matches!(initial.get(path), Some(Node::File { .. }))
                {
                    unit.remove_snapshot(Phase::PrepareWrite, &initial);
                }
                unit.operations.push(Operation {
                    phase: Phase::Write,
                    path: path.clone(),
                    kind: OperationKind::Write { data, executable },
                });
                units.push(unit);
            }
            UpperKind::Directory => {
                let initial =
                    host_snapshot(workspace.host_root(), path, false, SnapshotContents::None)?;
                if matches!(
                    initial.as_ref().and_then(|tree| tree.get(path)),
                    Some(Node::Directory)
                ) || upper_has_visible_children(workspace.overlay(), path)?
                {
                    // Nonempty upper directories are implicit parents of
                    // their children's units, not empty-dir changes.
                    continue;
                }
                let mut unit = Unit::new(
                    EffectiveChange::CreateDirectory { path: path.clone() },
                    path.clone(),
                );
                plan_parent_directories(
                    &mut unit,
                    workspace.host_root(),
                    path,
                    Phase::PrepareWrite,
                    Phase::Write,
                )?;
                if let Some(initial) = initial {
                    unit.remove_snapshot(Phase::PrepareWrite, &initial);
                }
                unit.operations.push(Operation {
                    phase: Phase::Write,
                    path: path.clone(),
                    kind: OperationKind::MakeDirectory,
                });
                units.push(unit);
            }
            UpperKind::Symlink => {
                return Err(WorkspaceError::new(format!(
                    "creating or replacing a symlink is unsupported: {}",
                    path.display()
                )));
            }
        }
    }

    for (to, from) in &moves {
        units.push(plan_move(&workspace, from, to).await?);
    }
    units = coalesce_nested_moves(units);

    units.sort_by(|left, right| {
        change_path(&left.change)
            .cmp(change_path(&right.change))
            .then_with(|| left.change.cmp(&right.change))
    });
    let mut path_units: BTreeMap<PathBuf, BTreeSet<usize>> = BTreeMap::new();
    for (index, unit) in units.iter().enumerate() {
        for path in &unit.request_paths {
            path_units
                .entry(host_path(&workspace, path)?)
                .or_default()
                .insert(index);
        }
    }

    let mut authorization_paths = Vec::with_capacity(path_units.len());
    let mut unit_decisions = vec![Vec::new(); units.len()];
    for (path, unit_indices) in path_units {
        let decision_index = authorization_paths.len();
        authorization_paths.push(path);
        for unit_index in unit_indices {
            unit_decisions
                .get_mut(unit_index)
                .ok_or_else(|| WorkspaceError::new("change unit index escaped its batch"))?
                .push(decision_index);
        }
    }

    let changes = units.iter().map(|unit| unit.change.clone()).collect();
    Ok(ChangeSet {
        host_root: workspace.host_root().to_path_buf(),
        changes,
        authorization_paths,
        unit_decisions,
        units,
    })
}

fn change_path(change: &EffectiveChange) -> &Path {
    match change {
        EffectiveChange::Write { path, .. }
        | EffectiveChange::CreateDirectory { path }
        | EffectiveChange::Delete { path, .. } => path,
        EffectiveChange::Move { from, .. } => from,
    }
}

/// A parent directory move already describes the final destination tree, so a
/// nested child move is not an independently deniable change. Fold its any
/// remaining operations (including an external child destination) into the
/// parent unit. This makes both parent-after-child and child-after-parent
/// rename chains all-or-nothing without overlapping approval units.
fn coalesce_nested_moves(units: Vec<Unit>) -> Vec<Unit> {
    let mut coalesced = Vec::<Unit>::new();
    for unit in units {
        let mut pending = Some(unit);
        let mut next = Vec::with_capacity(coalesced.len().saturating_add(1));
        for mut existing in coalesced {
            let Some(candidate) = pending.take() else {
                next.push(existing);
                continue;
            };
            match nested_move_parent(&existing, &candidate) {
                Some(true) => {
                    absorb_unit(&mut existing, candidate);
                    next.push(existing);
                }
                Some(false) => {
                    let mut candidate = candidate;
                    absorb_unit(&mut candidate, existing);
                    pending = Some(candidate);
                }
                None => {
                    next.push(existing);
                    pending = Some(candidate);
                }
            }
        }
        if let Some(unit) = pending {
            next.push(unit);
        }
        coalesced = next;
    }
    coalesced
}

/// Returns `Some(true)` when `left` is the parent move, `Some(false)` when
/// `right` is, and `None` for unrelated moves.
fn nested_move_parent(left: &Unit, right: &Unit) -> Option<bool> {
    let (
        EffectiveChange::Move {
            from: left_from,
            to: left_to,
            ..
        },
        EffectiveChange::Move {
            from: right_from,
            to: right_to,
            ..
        },
    ) = (&left.change, &right.change)
    else {
        return None;
    };
    if left_from != right_from {
        if is_within(right_from, left_from) {
            return Some(true);
        }
        if is_within(left_from, right_from) {
            return Some(false);
        }
    }
    if left_to != right_to {
        if is_within(right_to, left_to) {
            return Some(true);
        }
        if is_within(left_to, right_to) {
            return Some(false);
        }
    }
    None
}

fn absorb_unit(parent: &mut Unit, child: Unit) {
    parent.request_paths.extend(child.request_paths);
    parent.destination_roots.extend(child.destination_roots);
    parent.operations.extend(child.operations);
}

/// Fold the journal in operation order. Keys are current destinations; a
/// value is the original host source, or `None` for a source known to have
/// been recreated in the upper. Exact chains coalesce and exact round trips
/// disappear; descendants follow a subsequently renamed parent directory.
fn canonical_renames(workspace: &Workspace) -> BTreeMap<PathBuf, Option<PathBuf>> {
    let mut current_to_original = BTreeMap::<PathBuf, Option<PathBuf>>::new();
    for record in &workspace.renames {
        let exact_original = current_to_original.remove(&record.from);
        let descendants = current_to_original
            .keys()
            .filter(|path| is_within(path, &record.from))
            .cloned()
            .collect::<Vec<_>>();
        for path in descendants {
            if let Some(original) = current_to_original.remove(&path) {
                let rebased = rebase(&path, &record.from, &record.to);
                if original.as_ref() != Some(&rebased) {
                    current_to_original.insert(rebased, original);
                }
            }
        }

        let original = exact_original
            .or_else(|| {
                current_to_original
                    .iter()
                    .filter(|(current, _)| is_within(&record.from, current))
                    .max_by_key(|(current, _)| current.components().count())
                    .map(|(current, original)| {
                        original
                            .as_ref()
                            .map(|original| rebase(original, current, &record.from))
                    })
            })
            .unwrap_or_else(|| {
                // Once an original host source has moved, a new entry at its
                // old name is upper-created. Renaming that recreation must
                // not create a second move claiming (and deleting) the same
                // original source.
                let already_claimed = current_to_original
                    .values()
                    .flatten()
                    .any(|original| is_within(&record.from, original));
                if already_claimed {
                    None
                } else {
                    Some(record.from.clone())
                }
            });
        if original.as_ref() != Some(&record.to) {
            current_to_original.insert(record.to.clone(), original);
        } else {
            // The round trip also overwrites whatever move previously
            // occupied this destination.
            current_to_original.remove(&record.to);
        }
    }
    current_to_original
}

async fn effective_moves(workspace: &Workspace) -> Result<Vec<(PathBuf, PathBuf)>, WorkspaceError> {
    let mut effective = Vec::new();
    for (to, from) in canonical_renames(workspace) {
        let Some(from) = from else {
            continue;
        };
        if from == Path::new("/") || to == Path::new("/") {
            return Err(WorkspaceError::new(
                "moving the workspace root is unsupported",
            ));
        }
        if host_snapshot(workspace.host_root(), &from, false, SnapshotContents::None)?.is_none() {
            // An upper-created source is an ordinary create at its final path.
            continue;
        }
        match workspace.overlay().symlink_metadata(&to) {
            Ok(_) => effective.push((to, from)),
            Err(FsError::EntryNotFound) | Err(FsError::BaseNotDirectory) => {
                // Renaming and then deleting the destination is effectively a
                // deletion, which the remaining whiteouts describe.
            }
            Err(error) => return Err(error.into()),
        }
    }
    effective.sort();
    effective.dedup();
    Ok(effective)
}

async fn plan_move(workspace: &Workspace, from: &Path, to: &Path) -> Result<Unit, WorkspaceError> {
    let source = host_snapshot(workspace.host_root(), from, true, SnapshotContents::All)?
        .ok_or_else(|| {
            WorkspaceError::new(format!("move source disappeared: {}", from.display()))
        })?;
    let destination = virtual_snapshot(workspace.overlay(), to)
        .await?
        .ok_or_else(|| {
            WorkspaceError::new(format!("move destination disappeared: {}", to.display()))
        })?;
    let initial_destination =
        host_snapshot(workspace.host_root(), to, true, SnapshotContents::None)?;
    let source_kind = source
        .get(from)
        .map(Node::entry_kind)
        .unwrap_or(EntryKind::File);

    // On case-insensitive hosts a case-only source and destination name the
    // same existing entry. Copy-then-delete would delete the just-written
    // destination; an actual host rename is the one safe materialization.
    if from != to
        && !matches!(source.get(from), Some(Node::Symlink { .. }))
        && same_existing_host_entry(workspace.host_root(), from, to)?
    {
        let mut unit = Unit::new(
            EffectiveChange::Move {
                from: from.to_path_buf(),
                to: to.to_path_buf(),
                kind: source_kind,
            },
            from.to_path_buf(),
        );
        unit.destination_roots.insert(to.to_path_buf());
        unit.request_snapshot(&source);
        unit.request_snapshot(&destination);
        unit.operations.push(Operation {
            phase: Phase::PrepareDestination,
            path: from.to_path_buf(),
            kind: OperationKind::Rename {
                destination: to.to_path_buf(),
            },
        });
        match (source.get(from), destination.get(to)) {
            (
                Some(Node::File {
                    data: old,
                    executable,
                }),
                Some(Node::File { data: new, .. }),
            ) => {
                if old != new {
                    unit.operations.push(Operation {
                        phase: Phase::MaterializeDestination,
                        path: to.to_path_buf(),
                        kind: OperationKind::Write {
                            data: new.clone(),
                            executable: *executable,
                        },
                    });
                }
            }
            (Some(Node::Directory), Some(Node::Directory))
                if equivalent_case_tree(&source, &destination, from, to) => {}
            (Some(Node::Directory), Some(Node::Directory)) => {
                return Err(WorkspaceError::new(
                    "a case-only directory move with additional changes is unsupported",
                ));
            }
            _ => {
                return Err(WorkspaceError::new(
                    "case-only move changed the source entry kind",
                ));
            }
        }
        return Ok(unit);
    }

    let mut unit = Unit::new(
        EffectiveChange::Move {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            kind: source_kind,
        },
        from.to_path_buf(),
    );
    unit.destination_roots.insert(to.to_path_buf());
    unit.request_paths.insert(to.to_path_buf());
    plan_parent_directories(
        &mut unit,
        workspace.host_root(),
        to,
        Phase::PrepareDestination,
        Phase::MaterializeDestination,
    )?;
    if let Some(initial) = &initial_destination {
        for (path, old) in initial {
            let replace = destination.get(path).is_none_or(|new| !old.same_kind(new));
            if replace {
                unit.request_paths.insert(path.clone());
                unit.operations.push(Operation::remove(
                    Phase::PrepareDestination,
                    path.clone(),
                    old,
                ));
            }
        }
    }

    for (path, final_node) in &destination {
        let initial = initial_destination.as_ref().and_then(|tree| tree.get(path));
        match final_node {
            Node::Directory => {
                if !matches!(initial, Some(Node::Directory)) {
                    unit.request_paths.insert(path.clone());
                    unit.operations.push(Operation {
                        phase: Phase::MaterializeDestination,
                        path: path.clone(),
                        kind: OperationKind::MakeDirectory,
                    });
                }
            }
            Node::File { data, .. } => {
                let relative = path.strip_prefix(to).unwrap_or(path.as_path());
                let original_path = from.join(relative);
                let executable = source
                    .get(&original_path)
                    .and_then(executable_of)
                    .or_else(|| initial.and_then(executable_of));
                if matches!(initial, Some(Node::File { executable: old_executable, .. }) if *old_executable == executable)
                    && host_file_matches(workspace.host_root(), path, data)?
                {
                    continue;
                }
                unit.request_paths.insert(path.clone());
                unit.operations.push(Operation {
                    phase: Phase::MaterializeDestination,
                    path: path.clone(),
                    kind: OperationKind::Write {
                        data: data.clone(),
                        executable,
                    },
                });
            }
            Node::Symlink { .. } => {
                // A lower symlink with no exact upper entry is the very same
                // unchanged directory-merge entry, not a symlink to create.
                // Avoid comparing raw host and HostFS-rebased link targets.
                let unchanged_lower = matches!(initial, Some(Node::Symlink { .. }))
                    && matches!(
                        workspace.overlay().primary().symlink_metadata(path),
                        Err(FsError::EntryNotFound) | Err(FsError::BaseNotDirectory)
                    );
                if !unchanged_lower {
                    return Err(WorkspaceError::new(format!(
                        "materializing a symlink is unsupported: {}",
                        path.display()
                    )));
                }
            }
        }
    }

    // Only actual upper entries at the old source survive a move. A newly
    // created directory there starts empty: lower children belonged to the
    // moved tree and must not reappear through the merged overlay listing.
    let final_source = upper_virtual_snapshot(workspace.overlay(), from).await?;
    for (path, old) in &source {
        // If any old ancestor is being replaced by another kind, its whole
        // old subtree must leave before the replacement write. Deferring a
        // descendant until Phase::Delete would instead try to traverse the
        // newly written file (or delete inside another move's destination).
        let replacing_ancestor = source.iter().any(|(ancestor, old_ancestor)| {
            is_within(path, ancestor)
                && final_source
                    .as_ref()
                    .and_then(|tree| tree.get(ancestor))
                    .is_some_and(|new| !new.same_kind(old_ancestor))
        });
        let final_node = final_source.as_ref().and_then(|tree| tree.get(path));
        let phase = if replacing_ancestor {
            Phase::PrepareWrite
        } else {
            match final_node {
                None => Phase::Delete,
                Some(new) if new.same_kind(old) => continue,
                Some(_) => Phase::PrepareWrite,
            }
        };
        unit.request_paths.insert(path.clone());
        unit.operations
            .push(Operation::remove(phase, path.clone(), old));
    }
    Ok(unit)
}

fn executable_of(node: &Node) -> Option<bool> {
    match node {
        Node::File { executable, .. } => *executable,
        _ => None,
    }
}

fn upper_has_visible_children(overlay: &Overlay, path: &Path) -> Result<bool, WorkspaceError> {
    for entry in overlay.primary().read_dir(path)? {
        if entry?.is_white_out().is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn collect_upper(overlay: &Overlay) -> Result<BTreeMap<PathBuf, UpperKind>, WorkspaceError> {
    let upper = overlay.primary();
    let mut result = BTreeMap::new();
    let mut pending = vec![PathBuf::from("/")];
    while let Some(directory) = pending.pop() {
        for entry in upper.read_dir(&directory)? {
            let entry = entry?;
            if let Some(target) = entry.is_white_out() {
                result.entry(target).or_insert(UpperKind::Whiteout);
                continue;
            }
            let metadata = entry.metadata()?;
            let kind = if metadata.is_dir() {
                pending.push(entry.path.clone());
                UpperKind::Directory
            } else if metadata.is_file() {
                UpperKind::File
            } else if metadata.file_type().is_symlink() {
                UpperKind::Symlink
            } else {
                return Err(WorkspaceError::new(format!(
                    "unsupported special upper-layer entry: {}",
                    entry.path.display()
                )));
            };
            // A real entry wins if a malformed/manual upper contains both a
            // whiteout and its resurrected entry.
            result.insert(entry.path, kind);
        }
    }
    Ok(result)
}

async fn virtual_snapshot(
    overlay: &Overlay,
    root: &Path,
) -> Result<Option<Snapshot>, WorkspaceError> {
    if virtual_kind(overlay, root)?.is_none() {
        return Ok(None);
    }
    let mut snapshot = Snapshot::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = overlay.symlink_metadata(&path)?;
        let node = if metadata.is_dir() {
            for entry in effective_read_dir(overlay, &path)? {
                pending.push(entry?.path);
            }
            Node::Directory
        } else if metadata.is_file() {
            Node::File {
                data: read_virtual_file(overlay, &path).await?,
                executable: None,
            }
        } else if metadata.file_type().is_symlink() {
            Node::Symlink {
                target: overlay.readlink(&path)?,
            }
        } else {
            return Err(WorkspaceError::new(format!(
                "unsupported special virtual entry: {}",
                path.display()
            )));
        };
        snapshot.insert(path, node);
    }
    Ok(Some(snapshot))
}

/// Snapshot only entries explicitly recreated in the upper at a moved source.
/// The merged overlay would otherwise include lower children from the tree
/// that was moved away.
async fn upper_virtual_snapshot(
    overlay: &Overlay,
    root: &Path,
) -> Result<Option<Snapshot>, WorkspaceError> {
    match overlay.primary().symlink_metadata(root) {
        Ok(_) => {}
        Err(FsError::EntryNotFound) | Err(FsError::BaseNotDirectory) => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let Some(merged) = virtual_snapshot(overlay, root).await? else {
        return Ok(None);
    };
    let mut upper = Snapshot::new();
    for (path, node) in merged {
        match overlay.primary().symlink_metadata(&path) {
            Ok(_) => {
                upper.insert(path, node);
            }
            Err(FsError::EntryNotFound) | Err(FsError::BaseNotDirectory) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(upper))
}

fn equivalent_case_tree(source: &Snapshot, destination: &Snapshot, from: &Path, to: &Path) -> bool {
    source.len() == destination.len()
        && destination.iter().all(|(path, new)| {
            let relative = path.strip_prefix(to).unwrap_or(path.as_path());
            match source.get(&from.join(relative)) {
                Some(Node::File { data: old, .. }) => {
                    matches!(new, Node::File { data, .. } if data == old)
                }
                Some(Node::Directory) => matches!(new, Node::Directory),
                Some(Node::Symlink { target: old }) => {
                    matches!(new, Node::Symlink { target } if target == old)
                }
                None => false,
            }
        })
}

fn same_existing_host_entry(
    host_root: &Path,
    from: &Path,
    to: &Path,
) -> Result<bool, WorkspaceError> {
    let from = checked_host_io_path(host_root, from, true)?;
    let to = checked_host_io_path(host_root, to, true)?;
    let (Ok(from), Ok(to)) = (std::fs::canonicalize(from), std::fs::canonicalize(to)) else {
        return Ok(false);
    };
    Ok(from == to)
}

fn virtual_kind(overlay: &Overlay, path: &Path) -> Result<Option<EntryKind>, WorkspaceError> {
    match overlay.symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(Some(EntryKind::Directory)),
        Ok(_) => Ok(Some(EntryKind::File)),
        Err(FsError::EntryNotFound) | Err(FsError::BaseNotDirectory) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn read_virtual_file(overlay: &Overlay, path: &Path) -> Result<Vec<u8>, WorkspaceError> {
    let mut file = overlay.new_open_options().read(true).open(path)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).await.map_err(|error| {
        WorkspaceError::new(format!(
            "cannot read staged file {}: {error}",
            path.display()
        ))
    })?;
    Ok(data)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotContents {
    /// Kinds, paths, and metadata only: deletion/replacement needs no bytes.
    None,
    /// Materialize a moved tree, which needs every source file's bytes.
    All,
}

/// Compare one existing host file with staged bytes without allocating a
/// second whole-file buffer. Missing, unreadable, or different files are not
/// silently treated as equal; I/O failure aborts planning before authorization.
fn host_file_matches(
    host_root: &Path,
    virtual_path: &Path,
    expected: &[u8],
) -> Result<bool, WorkspaceError> {
    let host_path = checked_host_io_path(host_root, virtual_path, true)?;
    let mut file = std::fs::File::open(&host_path).map_err(|error| {
        WorkspaceError::new(format!(
            "cannot compare host file {}: {error}",
            host_path.display()
        ))
    })?;
    let mut offset = 0_usize;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| {
            WorkspaceError::new(format!(
                "cannot compare host file {}: {error}",
                host_path.display()
            ))
        })?;
        if read == 0 {
            return Ok(offset == expected.len());
        }
        let Some(expected_chunk) = expected.get(offset..offset.saturating_add(read)) else {
            return Ok(false);
        };
        if expected_chunk.len() != read || expected_chunk != buffer.get(..read).unwrap_or_default()
        {
            return Ok(false);
        }
        offset += read;
    }
}

/// Snapshot only a touched host subtree. Symlinks are recorded but never
/// followed, which also lets an unchanged lower symlink merge into a directory
/// destination without inventing symlink creation support. Contents are read
/// only for comparisons or move materialization, never merely for deletion.
fn host_snapshot(
    host_root: &Path,
    virtual_path: &Path,
    recursive: bool,
    contents: SnapshotContents,
) -> Result<Option<Snapshot>, WorkspaceError> {
    let host_path = checked_host_io_path(host_root, virtual_path, false)?;
    let metadata = match std::fs::symlink_metadata(&host_path) {
        Ok(metadata) => metadata,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(WorkspaceError::new(format!(
                "cannot inspect host path {}: {error}",
                host_path.display()
            )));
        }
    };
    let file_type = metadata.file_type();
    let node = if file_type.is_dir() {
        Node::Directory
    } else if file_type.is_file() {
        let data = if contents == SnapshotContents::All {
            std::fs::read(&host_path).map_err(|error| {
                WorkspaceError::new(format!(
                    "cannot read host file {}: {error}",
                    host_path.display()
                ))
            })?
        } else {
            Vec::new()
        };
        Node::File {
            data,
            executable: executable(&metadata),
        }
    } else if file_type.is_symlink() {
        Node::Symlink {
            target: std::fs::read_link(&host_path)?,
        }
    } else {
        return Err(WorkspaceError::new(format!(
            "unsupported special host entry: {}",
            host_path.display()
        )));
    };

    let mut snapshot = Snapshot::from([(virtual_path.to_path_buf(), node)]);
    if recursive && file_type.is_dir() {
        let mut entries = std::fs::read_dir(&host_path)?.collect::<Result<Vec<_>, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let child = virtual_path.join(entry.file_name());
            let descendants = if contents == SnapshotContents::All {
                SnapshotContents::All
            } else {
                SnapshotContents::None
            };
            if let Some(descendant_tree) = host_snapshot(host_root, &child, true, descendants)? {
                snapshot.extend(descendant_tree);
            }
        }
    }
    Ok(Some(snapshot))
}

#[cfg(unix)]
fn executable(metadata: &std::fs::Metadata) -> Option<bool> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(_metadata: &std::fs::Metadata) -> Option<bool> {
    None
}

fn host_path(workspace: &Workspace, virtual_path: &Path) -> Result<PathBuf, WorkspaceError> {
    workspace.host_path(virtual_path)
}

fn is_within(path: &Path, ancestor: &Path) -> bool {
    path == ancestor || path.starts_with(ancestor)
}

fn rebase(path: &Path, from: &Path, to: &Path) -> PathBuf {
    match path.strip_prefix(from) {
        Ok(relative) => to.join(relative),
        Err(_) => path.to_path_buf(),
    }
}

fn apply_operation(host_root: &Path, operation: Operation) -> Result<(), WorkspaceError> {
    let follow_final = matches!(
        &operation.kind,
        OperationKind::MakeDirectory | OperationKind::Write { .. }
    );
    let host_path = checked_host_io_path(host_root, &operation.path, follow_final)?;
    let result = match operation.kind {
        OperationKind::MakeDirectory => std::fs::create_dir_all(&host_path),
        OperationKind::Rename { destination } => {
            let destination = checked_host_io_path(host_root, &destination, false)?;
            std::fs::rename(&host_path, destination)
        }
        OperationKind::Write { data, executable } => {
            if let Some(parent) = host_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&host_path, data)?;
            set_executable(&host_path, executable)
        }
        OperationKind::Remove(EntryKind::File) => match remove_host_file(&host_path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            result => result,
        },
        OperationKind::Remove(EntryKind::Directory) => match std::fs::remove_dir(&host_path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            result => result,
        },
    };
    result.map_err(|error| {
        WorkspaceError::new(format!(
            "cannot apply staged operation to {}: {error}",
            host_path.display()
        ))
    })
}

#[cfg(not(windows))]
fn remove_host_file(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

#[cfg(windows)]
fn remove_host_file(path: &Path) -> std::io::Result<()> {
    // Windows directory symlinks and junctions are unlinked with remove_dir,
    // unlike ordinary files and file symlinks. metadata is used only to pick
    // the unlink operation; no content is read through the link.
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() && metadata.is_dir() {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: Option<bool>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(executable) = executable {
        let mut permissions = std::fs::metadata(path)?.permissions();
        let mode = permissions.mode();
        permissions.set_mode(if executable {
            mode | 0o111
        } else {
            mode & !0o111
        });
        std::fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path, _executable: Option<bool>) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use tabit_ext_sdk::ModificationDecision;
    use tokio::io::AsyncWriteExt;
    use virtual_fs::FileSystem as _;

    use super::{EffectiveChange, EntryKind, WriteKind};
    use crate::workspace::Workspace;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "tabit-python-changes-{label}-{}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, data: &[u8]) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, data).unwrap();
        }

        fn read(&self, relative: &str) -> Vec<u8> {
            std::fs::read(self.0.join(relative)).unwrap()
        }

        fn exists(&self, relative: &str) -> bool {
            self.0.join(relative).exists()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn workspace(temp: &TempDir) -> Workspace {
        Workspace::new(&temp.0, tokio::runtime::Handle::current()).unwrap()
    }

    async fn stage(workspace: &Workspace, path: &str, data: &[u8]) {
        let path = Path::new(path);
        if let Some(parent) = path.parent() {
            virtual_fs::create_dir_all(workspace.overlay(), parent).unwrap();
        }
        let mut file = workspace
            .overlay()
            .new_open_options()
            .create(true)
            .read(true)
            .truncate(true)
            .write(true)
            .open(path)
            .unwrap();
        file.write_all(data).await.unwrap();
        file.flush().await.unwrap();
    }

    fn allow(count: usize) -> Vec<ModificationDecision> {
        vec![ModificationDecision::Allow; count]
    }

    fn whiteout(workspace: &Workspace, path: &str) {
        let path = Path::new(path);
        let name = path.file_name().unwrap().to_string_lossy();
        let marker = path.parent().unwrap().join(format!(".wh.{name}"));
        workspace
            .overlay()
            .primary()
            .new_open_options()
            .create_new(true)
            .write(true)
            .open(marker)
            .unwrap();
    }

    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "could not create test junction");
    }

    async fn stage_nested_rename_chain(workspace: &mut Workspace, parent_after_child: bool) {
        stage(workspace, "/new-parent/keep.txt", b"keep").await;
        stage(workspace, "/new-parent/renamed/file.txt", b"child").await;
        whiteout(workspace, "/parent");
        if parent_after_child {
            workspace
                .record_rename(Path::new("/parent/child"), Path::new("/parent/renamed"))
                .unwrap();
            workspace
                .record_rename(Path::new("/parent"), Path::new("/new-parent"))
                .unwrap();
        } else {
            workspace
                .record_rename(Path::new("/parent"), Path::new("/new-parent"))
                .unwrap();
            workspace
                .record_rename(
                    Path::new("/new-parent/child"),
                    Path::new("/new-parent/renamed"),
                )
                .unwrap();
        }
    }

    async fn assert_nested_rename_denial(parent_after_child: bool) {
        let temp = TempDir::new(if parent_after_child {
            "parent-after-child-denial"
        } else {
            "child-after-parent-denial"
        });
        temp.write("parent/keep.txt", b"keep");
        temp.write("parent/child/file.txt", b"child");
        let mut workspace = workspace(&temp);
        stage_nested_rename_chain(&mut workspace, parent_after_child).await;

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[EffectiveChange::Move {
                from: PathBuf::from("/parent"),
                to: PathBuf::from("/new-parent"),
                kind: EntryKind::Directory,
            }]
        );
        let denied_index = changes
            .authorization_paths()
            .iter()
            .position(|path| *path == temp.0.join("parent"))
            .unwrap();
        let mut decisions = allow(changes.authorization_paths().len());
        decisions[denied_index] = ModificationDecision::Deny {
            reason: Some("parent move denied".to_string()),
        };
        let report = changes.apply(decisions).unwrap();

        assert!(report.applied.is_empty());
        assert!(report.incomplete.is_empty());
        assert_eq!(report.denied.len(), 1);
        assert!(!temp.exists("new-parent"));
        assert_eq!(temp.read("parent/keep.txt"), b"keep");
        assert_eq!(temp.read("parent/child/file.txt"), b"child");
    }

    #[tokio::test]
    async fn eliminates_identical_writes_and_create_then_delete() {
        let temp = TempDir::new("no-ops");
        temp.write("same.txt", b"same");
        let workspace = workspace(&temp);
        stage(&workspace, "/same.txt", b"same").await;
        stage(&workspace, "/temporary.txt", b"discard").await;
        workspace
            .overlay()
            .remove_file(Path::new("/temporary.txt"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert!(changes.is_empty());
        assert!(changes.authorization_paths().is_empty());
    }

    #[tokio::test]
    async fn whiteout_resurrection_compares_against_the_lower_file() {
        let temp = TempDir::new("resurrection");
        temp.write("file.txt", b"old");
        let workspace = workspace(&temp);
        workspace
            .overlay()
            .remove_file(Path::new("/file.txt"))
            .unwrap();
        assert!(
            workspace
                .overlay()
                .metadata(Path::new("/file.txt"))
                .is_err()
        );
        stage(&workspace, "/file.txt", b"old").await;

        let changes = workspace.into_change_set().await.unwrap();
        assert!(changes.is_empty());
        assert_eq!(temp.read("file.txt"), b"old");
    }

    #[tokio::test]
    async fn a_real_upper_entry_wins_over_a_stale_whiteout() {
        let temp = TempDir::new("real-beats-whiteout");
        temp.write("file.txt", b"old");
        let workspace = workspace(&temp);
        stage(&workspace, "/file.txt", b"new").await;
        workspace
            .overlay()
            .primary()
            .new_open_options()
            .create_new(true)
            .write(true)
            .open(Path::new("/.wh.file.txt"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[EffectiveChange::Write {
                path: PathBuf::from("/file.txt"),
                kind: WriteKind::Modify,
            }]
        );
        changes.apply(allow(1)).unwrap();
        assert_eq!(temp.read("file.txt"), b"new");
    }

    #[tokio::test]
    async fn directory_merges_produce_a_sorted_effective_diff() {
        let temp = TempDir::new("directory-merge");
        temp.write("dir/keep.txt", b"keep");
        temp.write("dir/remove.txt", b"remove");
        temp.write("dir/modify.txt", b"old");
        let workspace = workspace(&temp);
        workspace
            .overlay()
            .remove_file(Path::new("/dir/remove.txt"))
            .unwrap();
        stage(&workspace, "/dir/modify.txt", b"new").await;
        stage(&workspace, "/dir/new.txt", b"new").await;
        workspace.overlay().create_dir(Path::new("/empty")).unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[
                EffectiveChange::Write {
                    path: PathBuf::from("/dir/modify.txt"),
                    kind: WriteKind::Modify,
                },
                EffectiveChange::Write {
                    path: PathBuf::from("/dir/new.txt"),
                    kind: WriteKind::Create,
                },
                EffectiveChange::Delete {
                    path: PathBuf::from("/dir/remove.txt"),
                    kind: EntryKind::File,
                },
                EffectiveChange::CreateDirectory {
                    path: PathBuf::from("/empty"),
                },
            ]
        );
        let mut sorted = changes.authorization_paths().to_vec();
        sorted.sort();
        assert_eq!(changes.authorization_paths(), sorted);

        changes.apply(allow(4)).unwrap();
        assert_eq!(temp.read("dir/keep.txt"), b"keep");
        assert_eq!(temp.read("dir/modify.txt"), b"new");
        assert_eq!(temp.read("dir/new.txt"), b"new");
        assert!(!temp.exists("dir/remove.txt"));
        assert!(temp.0.join("empty").is_dir());
    }

    #[tokio::test]
    async fn rename_chains_coalesce_and_round_trips_cancel() {
        let temp = TempDir::new("rename-chains");
        temp.write("a.txt", b"a");
        temp.write("round.txt", b"round");
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/a.txt"), Path::new("/b.txt"))
            .await
            .unwrap();
        workspace
            .rename(Path::new("/b.txt"), Path::new("/c.txt"))
            .await
            .unwrap();
        workspace
            .rename(Path::new("/round.txt"), Path::new("/other.txt"))
            .await
            .unwrap();
        workspace
            .rename(Path::new("/other.txt"), Path::new("/round.txt"))
            .await
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[EffectiveChange::Move {
                from: PathBuf::from("/a.txt"),
                to: PathBuf::from("/c.txt"),
                kind: EntryKind::File,
            }]
        );
        changes.apply(allow(2)).unwrap();
        assert!(!temp.exists("a.txt"));
        assert!(!temp.exists("b.txt"));
        assert_eq!(temp.read("c.txt"), b"a");
        assert_eq!(temp.read("round.txt"), b"round");
    }

    #[tokio::test]
    async fn round_trip_removes_a_move_previously_overwriting_its_destination() {
        let temp = TempDir::new("round-trip-overwrite");
        temp.write("a.txt", b"a");
        temp.write("b.txt", b"b");
        temp.write("c.txt", b"c");
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/a.txt"), Path::new("/b.txt"))
            .await
            .unwrap();
        workspace
            .rename(Path::new("/c.txt"), Path::new("/a.txt"))
            .await
            .unwrap();
        workspace
            .rename(Path::new("/b.txt"), Path::new("/a.txt"))
            .await
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert!(
            changes
                .changes()
                .iter()
                .all(|change| !matches!(change, EffectiveChange::Move { .. }))
        );
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();
        assert_eq!(temp.read("a.txt"), b"a");
        assert!(!temp.exists("b.txt"));
        assert!(!temp.exists("c.txt"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn case_only_move_renames_instead_of_deleting_the_destination() {
        let temp = TempDir::new("case-only-move");
        temp.write("Foo.txt", b"contents");
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/Foo.txt"), Path::new("/foo.txt"))
            .await
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();
        assert_eq!(temp.read("foo.txt"), b"contents");
        let names = std::fs::read_dir(&temp.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names, &[std::ffi::OsString::from("foo.txt")]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_content_move_preserves_the_source_executable_bit() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new("move-executable");
        temp.write("source", b"same");
        temp.write("destination", b"same");
        std::fs::set_permissions(
            temp.0.join("source"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(
            temp.0.join("destination"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/source"), Path::new("/destination"))
            .await
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();
        let mode = std::fs::metadata(temp.0.join("destination"))
            .unwrap()
            .permissions()
            .mode();
        assert_ne!(mode & 0o111, 0);
        assert!(!temp.exists("source"));
    }

    #[tokio::test]
    async fn partial_move_denial_applies_neither_side_but_keeps_unrelated_writes() {
        let temp = TempDir::new("partial-denial");
        temp.write("source.txt", b"move me");
        temp.write("old.txt", b"old");
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/source.txt"), Path::new("/destination.txt"))
            .await
            .unwrap();
        stage(&workspace, "/old.txt", b"approved").await;

        let changes = workspace.into_change_set().await.unwrap();
        let source = temp.0.join("source.txt");
        let denied_index = changes
            .authorization_paths()
            .iter()
            .position(|path| *path == source)
            .unwrap();
        let mut decisions = allow(changes.authorization_paths().len());
        decisions[denied_index] = ModificationDecision::Deny {
            reason: Some("source stays".to_string()),
        };
        let report = changes.apply(decisions).unwrap();

        assert_eq!(report.applied.len(), 1);
        assert_eq!(report.denied.len(), 1);
        assert_eq!(report.denied[0].reason.as_deref(), Some("source stays"));
        assert_eq!(temp.read("source.txt"), b"move me");
        assert!(!temp.exists("destination.txt"));
        assert_eq!(temp.read("old.txt"), b"approved");
    }

    #[tokio::test]
    async fn directory_move_includes_descendants_and_merges_destination() {
        let temp = TempDir::new("directory-move");
        temp.write("source/nested/file.txt", b"moved");
        temp.write("destination/existing.txt", b"keep");
        let mut workspace = workspace(&temp);

        // virtual-fs 0.706 cannot copy a lower directory in OverlayFS::rename.
        // Stage the adapter's successful directory-rename result explicitly:
        // destination upper entries plus the source whiteout, then journal it.
        virtual_fs::create_dir_all(workspace.overlay(), Path::new("/destination/nested")).unwrap();
        stage(&workspace, "/destination/nested/file.txt", b"moved").await;
        workspace
            .overlay()
            .primary()
            .new_open_options()
            .create_new(true)
            .write(true)
            .open(Path::new("/.wh.source"))
            .unwrap();
        workspace
            .record_rename(Path::new("/source"), Path::new("/destination"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[EffectiveChange::Move {
                from: PathBuf::from("/source"),
                to: PathBuf::from("/destination"),
                kind: EntryKind::Directory,
            }]
        );
        assert!(
            changes
                .authorization_paths()
                .contains(&temp.0.join("source/nested/file.txt"))
        );
        assert!(
            changes
                .authorization_paths()
                .contains(&temp.0.join("destination/nested/file.txt"))
        );
        assert!(
            !changes
                .authorization_paths()
                .contains(&temp.0.join("destination/existing.txt"))
        );
        let expected_authorization = [
            "destination",
            "destination/nested",
            "destination/nested/file.txt",
            "source",
            "source/nested",
            "source/nested/file.txt",
        ]
        .into_iter()
        .map(|path| temp.0.join(path))
        .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            changes
                .authorization_paths()
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            expected_authorization
        );
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();

        assert!(!temp.exists("source"));
        assert_eq!(temp.read("destination/nested/file.txt"), b"moved");
        assert_eq!(temp.read("destination/existing.txt"), b"keep");
    }

    #[tokio::test]
    async fn denying_an_implicit_parent_denies_the_child_write() {
        let temp = TempDir::new("parent-denial");
        let workspace = workspace(&temp);
        stage(&workspace, "/newdir/file.txt", b"new").await;

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(changes.changes().len(), 1);
        let parent = temp.0.join("newdir");
        let parent_index = changes
            .authorization_paths()
            .iter()
            .position(|path| *path == parent)
            .unwrap();
        let mut decisions = allow(changes.authorization_paths().len());
        decisions[parent_index] = ModificationDecision::Deny { reason: None };
        let report = changes.apply(decisions).unwrap();

        assert!(report.applied.is_empty());
        assert_eq!(report.denied.len(), 1);
        assert!(!temp.exists("newdir"));
    }

    #[tokio::test]
    async fn move_then_replace_source_directory_with_a_file_applies_in_order() {
        let temp = TempDir::new("source-replacement");
        temp.write("a/child.txt", b"child");
        let mut workspace = workspace(&temp);
        stage(&workspace, "/b/child.txt", b"child").await;
        workspace
            .overlay()
            .primary()
            .new_open_options()
            .create_new(true)
            .write(true)
            .open(Path::new("/.wh.a"))
            .unwrap();
        workspace
            .record_rename(Path::new("/a"), Path::new("/b"))
            .unwrap();
        stage(&workspace, "/a", b"replacement").await;

        let changes = workspace.into_change_set().await.unwrap();
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();

        assert_eq!(temp.read("a"), b"replacement");
        assert_eq!(temp.read("b/child.txt"), b"child");
    }

    #[tokio::test]
    async fn directory_move_can_replace_a_lower_file_with_an_upper_directory() {
        let temp = TempDir::new("move-directory-replaces-file");
        temp.write("source/nested/child.txt", b"child");
        temp.write("destination", b"old file");
        let mut workspace = workspace(&temp);
        workspace
            .overlay()
            .primary()
            .create_dir(Path::new("/destination"))
            .unwrap();
        stage(&workspace, "/destination/nested/child.txt", b"child").await;
        whiteout(&workspace, "/source");
        workspace
            .record_rename(Path::new("/source"), Path::new("/destination"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(changes.changes().len(), 1);
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();

        assert_eq!(temp.read("destination/nested/child.txt"), b"child");
        assert!(!temp.exists("source"));
    }

    #[tokio::test]
    async fn recreated_rename_source_does_not_claim_the_original_twice() {
        let temp = TempDir::new("recreated-source");
        temp.write("a.txt", b"original");
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/a.txt"), Path::new("/b.txt"))
            .await
            .unwrap();
        stage(&workspace, "/a.txt", b"recreated").await;
        workspace
            .rename(Path::new("/a.txt"), Path::new("/c.txt"))
            .await
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert!(changes.changes().contains(&EffectiveChange::Move {
            from: PathBuf::from("/a.txt"),
            to: PathBuf::from("/b.txt"),
            kind: EntryKind::File,
        }));
        assert!(changes.changes().contains(&EffectiveChange::Write {
            path: PathBuf::from("/c.txt"),
            kind: WriteKind::Create,
        }));
        let denied_index = changes
            .authorization_paths()
            .iter()
            .position(|path| *path == temp.0.join("b.txt"))
            .unwrap();
        let mut decisions = allow(changes.authorization_paths().len());
        decisions[denied_index] = ModificationDecision::Deny { reason: None };
        changes.apply(decisions).unwrap();

        assert_eq!(temp.read("a.txt"), b"original");
        assert!(!temp.exists("b.txt"));
        assert_eq!(temp.read("c.txt"), b"recreated");
    }

    #[tokio::test]
    async fn file_to_directory_parent_replacement_is_one_child_unit() {
        let temp = TempDir::new("parent-type-replacement");
        temp.write("a", b"old file");
        let workspace = workspace(&temp);
        workspace
            .overlay()
            .primary()
            .create_dir(Path::new("/a"))
            .unwrap();
        stage(&workspace, "/a/b.txt", b"child").await;

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(changes.changes().len(), 1);
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();

        assert_eq!(temp.read("a/b.txt"), b"child");
    }

    #[tokio::test]
    async fn directory_delete_authorizes_descendants_and_removes_deepest_first() {
        let temp = TempDir::new("directory-delete");
        temp.write("dir/nested/file.txt", b"file");
        let workspace = workspace(&temp);
        workspace.overlay().remove_dir(Path::new("/dir")).unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert!(changes.authorization_paths().contains(&temp.0.join("dir")));
        assert!(
            changes
                .authorization_paths()
                .contains(&temp.0.join("dir/nested/file.txt"))
        );
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();
        assert!(!temp.exists("dir"));
    }

    #[test]
    fn symlinks_and_files_are_different_replacement_kinds() {
        let file = super::Node::File {
            data: Vec::new(),
            executable: None,
        };
        let symlink = super::Node::Symlink {
            target: PathBuf::from("target"),
        };
        assert!(!file.same_kind(&symlink));
    }

    #[tokio::test]
    async fn same_kind_rename_swaps_preserve_both_materialized_destinations() {
        let temp = TempDir::new("same-kind-swap");
        temp.write("a", b"old a");
        temp.write("b", b"old b");
        let mut workspace = workspace(&temp);
        stage(&workspace, "/a", b"old b").await;
        stage(&workspace, "/b", b"old a").await;
        workspace
            .record_rename(Path::new("/a"), Path::new("/tmp"))
            .unwrap();
        workspace
            .record_rename(Path::new("/b"), Path::new("/a"))
            .unwrap();
        workspace
            .record_rename(Path::new("/tmp"), Path::new("/b"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(changes.changes().len(), 2);
        let count = changes.authorization_paths().len();
        let report = changes.apply(allow(count)).unwrap();

        assert_eq!(report.applied.len(), 2);
        assert!(report.incomplete.is_empty());
        assert_eq!(temp.read("a"), b"old b");
        assert_eq!(temp.read("b"), b"old a");
    }

    #[tokio::test]
    async fn mixed_kind_rename_swaps_do_not_delete_materialized_destinations() {
        let temp = TempDir::new("mixed-kind-swap");
        temp.write("a", b"old file");
        temp.write("b/child.txt", b"old child");
        let mut workspace = workspace(&temp);
        workspace
            .overlay()
            .primary()
            .create_dir(Path::new("/a"))
            .unwrap();
        stage(&workspace, "/a/child.txt", b"new child").await;
        let mut file = workspace
            .overlay()
            .primary()
            .new_open_options()
            .create(true)
            .write(true)
            .truncate(true)
            .open(Path::new("/b"))
            .unwrap();
        file.write_all(b"new file").await.unwrap();
        workspace
            .record_rename(Path::new("/a"), Path::new("/tmp"))
            .unwrap();
        workspace
            .record_rename(Path::new("/b"), Path::new("/a"))
            .unwrap();
        workspace
            .record_rename(Path::new("/tmp"), Path::new("/b"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(changes.changes().len(), 2);
        let count = changes.authorization_paths().len();
        changes.apply(allow(count)).unwrap();

        assert_eq!(temp.read("a/child.txt"), b"new child");
        assert_eq!(temp.read("b"), b"new file");
    }

    #[tokio::test]
    async fn recreating_a_moved_source_directory_leaves_it_empty() {
        let temp = TempDir::new("recreated-empty-source");
        temp.write("old/nested/child.txt", b"child");
        let mut workspace = workspace(&temp);
        stage(&workspace, "/new/nested/child.txt", b"child").await;
        whiteout(&workspace, "/old");
        workspace
            .record_rename(Path::new("/old"), Path::new("/new"))
            .unwrap();
        workspace
            .overlay()
            .primary()
            .create_dir(Path::new("/old"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[EffectiveChange::Move {
                from: PathBuf::from("/old"),
                to: PathBuf::from("/new"),
                kind: EntryKind::Directory,
            }]
        );
        let count = changes.authorization_paths().len();
        let report = changes.apply(allow(count)).unwrap();

        assert!(!report.cancelled);
        assert!(report.incomplete.is_empty());
        assert_eq!(temp.read("new/nested/child.txt"), b"child");
        assert!(temp.0.join("old").is_dir());
        assert_eq!(std::fs::read_dir(temp.0.join("old")).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn denying_parent_after_child_rename_denies_the_single_coalesced_move() {
        assert_nested_rename_denial(true).await;
    }

    #[tokio::test]
    async fn denying_child_after_parent_rename_denies_the_single_coalesced_move() {
        assert_nested_rename_denial(false).await;
    }

    #[tokio::test]
    async fn coalesced_nested_renames_apply_the_complete_final_tree() {
        for parent_after_child in [true, false] {
            let temp = TempDir::new(if parent_after_child {
                "parent-after-child-success"
            } else {
                "child-after-parent-success"
            });
            temp.write("parent/keep.txt", b"keep");
            temp.write("parent/child/file.txt", b"child");
            let mut workspace = workspace(&temp);
            stage_nested_rename_chain(&mut workspace, parent_after_child).await;
            let changes = workspace.into_change_set().await.unwrap();
            assert_eq!(changes.changes().len(), 1);
            let count = changes.authorization_paths().len();

            let report = changes.apply(allow(count)).unwrap();

            assert_eq!(report.applied.len(), 1);
            assert!(report.incomplete.is_empty());
            assert!(!temp.exists("parent"));
            assert_eq!(temp.read("new-parent/keep.txt"), b"keep");
            assert_eq!(temp.read("new-parent/renamed/file.txt"), b"child");
        }
    }

    #[tokio::test]
    async fn whiteout_markers_do_not_make_a_new_empty_directory_nonempty() {
        let temp = TempDir::new("whiteout-only-empty-directory");
        let workspace = workspace(&temp);
        workspace
            .overlay()
            .primary()
            .create_dir(Path::new("/empty"))
            .unwrap();
        workspace
            .overlay()
            .primary()
            .new_open_options()
            .create_new(true)
            .write(true)
            .open(Path::new("/empty/.wh.discarded"))
            .unwrap();

        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(
            changes.changes(),
            &[EffectiveChange::CreateDirectory {
                path: PathBuf::from("/empty"),
            }]
        );
        changes.apply(allow(1)).unwrap();
        assert!(temp.0.join("empty").is_dir());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deletion_does_not_read_the_file_being_deleted() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = TempDir::new("delete-without-read");
        temp.write("write-only.bin", b"contents that deletion does not need");
        std::fs::set_permissions(
            temp.0.join("write-only.bin"),
            std::fs::Permissions::from_mode(0o200),
        )
        .unwrap();
        let workspace = workspace(&temp);
        whiteout(&workspace, "/write-only.bin");
        let changes = workspace.into_change_set().await.unwrap();
        changes.apply(allow(1)).unwrap();
        assert!(!temp.0.join("write-only.bin").exists());
    }

    #[tokio::test]
    async fn cancellation_before_the_first_operation_reports_an_incomplete_change() {
        let temp = TempDir::new("cancel-before-first");
        let workspace = workspace(&temp);
        stage(&workspace, "/file.txt", b"new").await;
        let changes = workspace.into_change_set().await.unwrap();
        let expected = EffectiveChange::Write {
            path: PathBuf::from("/file.txt"),
            kind: WriteKind::Create,
        };

        let report = changes.apply_with_cancellation(allow(1), || true).unwrap();

        assert!(report.cancelled);
        assert!(report.applied.is_empty());
        assert!(report.denied.is_empty());
        assert!(report.completed_operations.is_empty());
        assert_eq!(report.incomplete, vec![expected]);
        assert!(!temp.exists("file.txt"));
    }

    #[tokio::test]
    async fn cancellation_between_operations_reports_a_partial_move_honestly() {
        let temp = TempDir::new("cancel-between-operations");
        temp.write("old/nested/child.txt", b"child");
        let mut workspace = workspace(&temp);
        stage(&workspace, "/new/nested/child.txt", b"child").await;
        whiteout(&workspace, "/old");
        workspace
            .record_rename(Path::new("/old"), Path::new("/new"))
            .unwrap();
        let changes = workspace.into_change_set().await.unwrap();
        let expected = EffectiveChange::Move {
            from: PathBuf::from("/old"),
            to: PathBuf::from("/new"),
            kind: EntryKind::Directory,
        };
        let count = changes.authorization_paths().len();
        let mut polls = 0;

        let report = changes
            .apply_with_cancellation(allow(count), || {
                polls += 1;
                polls == 2
            })
            .unwrap();

        assert!(report.cancelled);
        assert!(report.applied.is_empty());
        assert!(report.denied.is_empty());
        assert_eq!(report.completed_operations, vec![PathBuf::from("/new")]);
        assert_eq!(report.incomplete, vec![expected]);
        assert!(temp.0.join("new").is_dir());
        assert!(!temp.exists("new/nested"));
        assert_eq!(temp.read("old/nested/child.txt"), b"child");
    }

    #[tokio::test]
    async fn cancellation_during_the_final_operation_still_reports_the_completed_write() {
        let temp = TempDir::new("cancel-final-operation");
        let workspace = workspace(&temp);
        stage(&workspace, "/file.txt", b"new").await;
        let changes = workspace.into_change_set().await.unwrap();
        let expected = changes.changes().to_vec();
        let mut polls = 0;

        let report = changes
            .apply_with_cancellation(allow(1), || {
                polls += 1;
                polls == 2
            })
            .unwrap();

        assert!(report.cancelled);
        assert_eq!(report.applied, expected);
        assert!(report.incomplete.is_empty());
        assert_eq!(
            report.completed_operations,
            vec![PathBuf::from("/file.txt")]
        );
        assert_eq!(temp.read("file.txt"), b"new");
    }

    #[tokio::test]
    async fn cancellation_does_not_complete_a_move_whose_cleanup_was_delegated() {
        let temp = TempDir::new("cancel-delegated-cleanup");
        temp.write("a", b"same");
        temp.write("b", b"same");
        temp.write("c/child.txt", b"child");
        let mut workspace = workspace(&temp);
        workspace
            .rename(Path::new("/a"), Path::new("/b"))
            .await
            .unwrap();
        workspace
            .overlay()
            .primary()
            .create_dir(Path::new("/a"))
            .unwrap();
        stage(&workspace, "/a/child.txt", b"child").await;
        whiteout(&workspace, "/c");
        workspace
            .record_rename(Path::new("/c"), Path::new("/a"))
            .unwrap();
        let changes = workspace.into_change_set().await.unwrap();
        assert_eq!(changes.changes().len(), 2);
        let count = changes.authorization_paths().len();

        let report = changes
            .apply_with_cancellation(allow(count), || true)
            .unwrap();

        assert!(report.cancelled);
        assert!(report.applied.is_empty());
        assert_eq!(report.incomplete.len(), 2);
        assert!(report.completed_operations.is_empty());
        assert_eq!(temp.read("a"), b"same");
        assert_eq!(temp.read("b"), b"same");
        assert_eq!(temp.read("c/child.txt"), b"child");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn planning_rejects_a_unix_symlinked_host_ancestor() {
        let temp = TempDir::new("symlink-ancestor");
        let outside = TempDir::new("symlink-ancestor-outside");
        std::os::unix::fs::symlink(&outside.0, temp.0.join("link")).unwrap();
        let workspace = workspace(&temp);
        stage(&workspace, "/link/escape.txt", b"escape").await;

        let error = workspace.into_change_set().await.unwrap_err();
        assert!(error.to_string().contains("symlink"));
        assert!(!outside.exists("escape.txt"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn application_rechecks_a_symlink_introduced_after_planning() {
        let temp = TempDir::new("application-symlink-ancestor");
        let outside = TempDir::new("application-symlink-outside");
        let workspace = workspace(&temp);
        stage(&workspace, "/newdir/escape.txt", b"escape").await;
        let changes = workspace.into_change_set().await.unwrap();
        let count = changes.authorization_paths().len();
        std::os::unix::fs::symlink(&outside.0, temp.0.join("newdir")).unwrap();

        assert!(changes.apply(allow(count)).is_err());
        assert!(!outside.exists("escape.txt"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn planning_rejects_a_windows_junctioned_host_ancestor() {
        let temp = TempDir::new("junction-ancestor");
        let outside = TempDir::new("junction-ancestor-outside");
        junction(&temp.0.join("link"), &outside.0);
        let workspace = workspace(&temp);
        stage(&workspace, "/link/escape.txt", b"escape").await;

        let error = workspace.into_change_set().await.unwrap_err();
        assert!(error.to_string().contains("reparse point"));
        assert!(!outside.exists("escape.txt"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn application_rechecks_a_junction_introduced_after_planning() {
        let temp = TempDir::new("application-junction-ancestor");
        let outside = TempDir::new("application-junction-outside");
        let workspace = workspace(&temp);
        stage(&workspace, "/newdir/escape.txt", b"escape").await;
        let changes = workspace.into_change_set().await.unwrap();
        let count = changes.authorization_paths().len();
        junction(&temp.0.join("newdir"), &outside.0);

        assert!(changes.apply(allow(count)).is_err());
        assert!(!outside.exists("escape.txt"));
    }

    #[tokio::test]
    async fn decision_count_mismatch_cannot_write() {
        let temp = TempDir::new("decision-count");
        temp.write("file.txt", b"old");
        let workspace = workspace(&temp);
        stage(&workspace, "/file.txt", b"new").await;
        let changes = workspace.into_change_set().await.unwrap();

        assert!(changes.apply(Vec::new()).is_err());
        assert_eq!(temp.read("file.txt"), b"old");
    }

    #[tokio::test]
    async fn upper_symlink_creation_fails_explicitly_during_planning() {
        let temp = TempDir::new("symlink");
        temp.write("target.txt", b"target");
        let workspace = workspace(&temp);
        workspace
            .overlay()
            .create_symlink(Path::new("/target.txt"), Path::new("/link.txt"))
            .unwrap();

        let error = workspace.into_change_set().await.unwrap_err();
        assert!(error.to_string().contains("symlink"));
        assert!(!temp.exists("link.txt"));
    }
}
