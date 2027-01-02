//! Bounded path selection with deterministic refusal order.

use ignore::{DirEntry, WalkBuilder};
use rift_error::{RiftError, errors};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{SOURCE_FILES_FIELD, check_cancelled, denied_below, walked_entry};

const SCOPE: rift_tracing::InstrumentScope =
    rift_tracing::InstrumentScope::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
static DIRECTORY_WALKS: rift_tracing::Counter<0> =
    rift_tracing::Counter::declare(SCOPE, "index.directory_walks", "{walk}", &[]);

/// Selects at most `files_max` paths, including `held` paths from an earlier walk, and adds
/// the folders this process has no permission to list to `denied`.
///
/// The walk runs on its calling worker and sorts accepted paths before publication.
/// Keep the stored path for reads alongside the projected value.
pub(super) fn selected_walk<T: Send>(
    root: &Path,
    builder: &WalkBuilder,
    files_max: usize,
    held: usize,
    denied: &mut BTreeSet<PathBuf>,
    cancelled: &(dyn Fn() -> bool + Sync),
    select: impl Fn(&DirEntry) -> Result<Option<T>, RiftError> + Sync,
) -> Result<Vec<(PathBuf, T)>, RiftError> {
    walk(
        root,
        builder,
        (files_max, held),
        denied,
        cancelled,
        select,
        |_, value| Ok(value),
    )
}

/// Projects each selected entry once after admission.
/// Adds the folders this process has no permission to list to `denied`.
pub(super) fn projected_walk<Selected: Send, Value: Send>(
    root: &Path,
    builder: &WalkBuilder,
    (files_max, held): (usize, usize),
    denied: &mut BTreeSet<PathBuf>,
    cancelled: &(dyn Fn() -> bool + Sync),
    select: impl Fn(&DirEntry) -> Result<Option<Selected>, RiftError> + Sync,
    project: impl Fn(&Path, Selected) -> Result<Value, RiftError> + Sync,
) -> Result<Vec<(PathBuf, Value)>, RiftError> {
    walk(
        root,
        builder,
        (files_max, held),
        denied,
        cancelled,
        select,
        project,
    )
}

fn walk<Selected: Send, Value: Send>(
    root: &Path,
    builder: &WalkBuilder,
    (files_max, held): (usize, usize),
    denied: &mut BTreeSet<PathBuf>,
    cancelled: &(dyn Fn() -> bool + Sync),
    select: impl Fn(&DirEntry) -> Result<Option<Selected>, RiftError> + Sync,
    project: impl Fn(&Path, Selected) -> Result<Value, RiftError> + Sync,
) -> Result<Vec<(PathBuf, Value)>, RiftError> {
    check_cancelled(cancelled)?;
    DIRECTORY_WALKS.add(1);
    let mut spellings = std::collections::BTreeMap::<PathBuf, usize>::new();
    let mut selected: Vec<(PathBuf, Selected)> = Vec::new();
    for (position, entry) in builder.build().enumerate() {
        if position.is_multiple_of(64) {
            crate::read_turn();
        }
        check_cancelled(cancelled)?;
        if let Some(path) = entry
            .as_ref()
            .err()
            .and_then(|error| denied_below(root, error))
        {
            denied.insert(path);
            continue;
        }
        let Some(entry) = walked_entry(root, entry)? else {
            continue;
        };
        let Some(value) = select(&entry)? else {
            continue;
        };
        if entry.file_type().is_some_and(|kind| kind.is_file())
            && competing_file(root, entry.path(), &mut spellings, &mut selected)
        {
            continue;
        }
        if selected.len() >= files_max.saturating_sub(held) {
            return errors::index::workspace_too_many_files()
                .path(entry.path())
                .field(SOURCE_FILES_FIELD)
                .observed(files_max.saturating_add(1))
                .maximum(files_max)
                .fail();
        }
        selected.push((entry.into_path(), value));
    }
    check_cancelled(cancelled)?;
    selected
        .into_iter()
        .enumerate()
        .map(|(position, (path, value))| {
            if position.is_multiple_of(64) {
                crate::read_turn();
            }
            check_cancelled(cancelled)?;
            let value = project(&path, value)?;
            Ok((path, value))
        })
        .collect::<Result<Vec<_>, RiftError>>()
        .map(in_path_order)
}

/// Only complete file paths compete. Projection is by served address, so when
/// a better spelling arrives only the path to open changes. Neither consumes
/// a second file slot. Directories always retain their own ignore files.
pub(super) fn competing_file<T>(
    root: &Path,
    candidate: &Path,
    spellings: &mut std::collections::BTreeMap<PathBuf, usize>,
    selected: &mut [(PathBuf, T)],
) -> bool {
    if candidate
        .strip_prefix(root)
        .unwrap_or(candidate)
        .as_os_str()
        .as_encoded_bytes()
        .is_ascii()
    {
        return false;
    }
    let served = super::composed_below(root, candidate);
    let Some(&slot) = spellings.get(served.as_ref()) else {
        spellings.insert(served.into_owned(), selected.len());
        return false;
    };
    let kept = &mut selected[slot].0;
    let loser = if candidate == served.as_ref()
        || (kept.as_path() != served.as_ref() && candidate < kept.as_path())
    {
        std::mem::replace(kept, candidate.to_path_buf())
    } else {
        candidate.to_path_buf()
    };
    if let Ok(name) = loser.strip_prefix(root) {
        rift_history::log_second_spelling(root, &name.to_string_lossy());
    }
    true
}

/// `selected` sorted by path. The walk has already removed competing spellings.
fn in_path_order<Value>(mut selected: Vec<(PathBuf, Value)>) -> Vec<(PathBuf, Value)> {
    selected.sort_by(|left, right| left.0.cmp(&right.0));
    selected.dedup_by(|next, kept| next.0 == kept.0);
    selected
}

#[cfg(test)]
fn serial_selected_walk<T>(
    root: &Path,
    builder: &WalkBuilder,
    files_max: usize,
    held: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
    select: impl Fn(&DirEntry) -> Result<Option<T>, RiftError>,
) -> Result<Vec<(PathBuf, T)>, RiftError> {
    serial_projected_walk(
        root,
        builder,
        files_max,
        held,
        cancelled,
        select,
        |_, value| Ok(value),
    )
}

#[cfg(test)]
fn serial_projected_walk<Selected, Value>(
    root: &Path,
    builder: &WalkBuilder,
    files_max: usize,
    held: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
    select: impl Fn(&DirEntry) -> Result<Option<Selected>, RiftError>,
    project: impl Fn(&Path, Selected) -> Result<Value, RiftError>,
) -> Result<Vec<(PathBuf, Value)>, RiftError> {
    DIRECTORY_WALKS.add(1);
    let mut selected = Vec::new();
    for entry in builder.build() {
        check_cancelled(cancelled)?;
        let Some(entry) = walked_entry(root, entry)? else {
            continue;
        };
        let Some(value) = select(&entry)? else {
            continue;
        };
        if selected.len() >= files_max.saturating_sub(held) {
            return errors::index::workspace_too_many_files()
                .path(entry.path())
                .field(SOURCE_FILES_FIELD)
                .observed(files_max.saturating_add(1))
                .maximum(files_max)
                .fail();
        }
        let path = entry.into_path();
        let value = project(&path, value)?;
        selected.push((path, value));
    }
    Ok(in_path_order(selected))
}

#[cfg(test)]
mod tests {
    use super::{projected_walk, selected_walk, serial_selected_walk};
    use crate::workspace::{
        GitignoreChain, WorkspaceIndexLimits, source_walk_builder, walked_file,
    };
    use ignore::DirEntry;
    use rift_analysis::PathMatcher;
    use rift_error::errors;
    use std::path::{Path, PathBuf};
    use std::{collections::BTreeSet, fs, sync::Arc};

    #[test]
    fn only_complete_paths_compete_in_either_listing_order() {
        let root = Path::new("/work/example-project");
        for (first, second) in [("café", "cafe\u{301}"), ("cafe\u{301}", "café")] {
            let mut selected = Vec::new();
            let mut spellings = std::collections::BTreeMap::new();
            for (folder, file) in [
                (first, "one.rs"),
                (second, "two.rs"),
                (first, "both.rs"),
                (second, "both.rs"),
            ] {
                let path = root.join(folder).join(file);
                if !super::competing_file(root, &path, &mut spellings, &mut selected) {
                    selected.push((path, ()));
                }
            }
            assert_eq!(selected.len(), 3);
            assert_eq!(selected[0].0, root.join(first).join("one.rs"));
            assert_eq!(selected[1].0, root.join(second).join("two.rs"));
            assert_eq!(selected[2].0, root.join("café/both.rs"));
        }
    }

    fn fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        for name in [
            "src",
            "nested/.git",
            "ignored",
            "target",
            ".rift",
            "too/deep",
        ] {
            fs::create_dir_all(root.join(name)).expect("fixture directory");
        }
        rift_history::fixture::init(root);
        rift_history::fixture::init(&root.join("nested"));
        for (path, bytes) in [
            (".gitignore", b"ignored/\n*.tmp\n".as_slice()),
            ("src/.gitignore", b"hidden.rs\n"),
            ("nested/.gitignore", b"hidden.rs\n"),
            ("src/lib.rs", b"pub fn kept() {}"),
            ("src/hidden.rs", b"pub fn hidden() {}"),
            ("nested/kept.rs", b"pub fn nested() {}"),
            ("nested/hidden.rs", b"pub fn hidden() {}"),
            ("ignored/forced.rs", b"pub fn forced() {}"),
            ("scratch.tmp", b"ignored"),
            ("refused.rs", b"\xff\0"),
            ("large.txt", b"larger than a small file bound"),
            ("target/hidden.rs", b"pub fn hidden() {}"),
            (".rift/hidden.rs", b"pub fn hidden() {}"),
            ("too/deep/kept.rs", b"pub fn deep() {}"),
        ] {
            fs::write(root.join(path), bytes).expect("fixture file");
        }
        directory
    }

    fn compare_walks(root: &Path, respect_gitignore: bool) -> Vec<PathBuf> {
        let matcher =
            Arc::new(PathMatcher::build(root, &[], &["too/**".to_owned()]).expect("source policy"));
        let limits = WorkspaceIndexLimits::default();
        let chain = respect_gitignore.then(|| {
            GitignoreChain::build_cancellable(root, limits, Arc::clone(&matcher), None, &|| false)
                .map(Arc::new)
                .expect("ignore files")
        });
        let builder = source_walk_builder(root, 8, chain.clone(), Some(matcher), None);
        let select = |entry: &DirEntry| {
            let file = walked_file(root, entry, 8)?.filter(|path| {
                chain
                    .as_ref()
                    .is_none_or(|chain| !chain.excludes(path, false))
            });
            Ok(file.map(|_| ()))
        };
        let parallel = selected_walk(
            root,
            &builder,
            100,
            0,
            &mut BTreeSet::new(),
            &|| false,
            select,
        )
        .expect("parallel walk");
        let serial =
            serial_selected_walk(root, &builder, 100, 0, &|| false, select).expect("serial walk");
        assert_eq!(parallel, serial);
        parallel
            .into_iter()
            .map(|(path, ())| {
                path.strip_prefix(root)
                    .expect("relative path")
                    .to_path_buf()
            })
            .collect()
    }

    #[test]
    fn parallel_and_serial_walk_select_the_same_ignored_nested_and_refused_files() {
        let directory = fixture();
        let selected = compare_walks(directory.path(), true);
        for kept in ["src/lib.rs", "nested/kept.rs", "refused.rs", "large.txt"] {
            assert!(
                selected.contains(&PathBuf::from(kept)),
                "{kept}: {selected:?}"
            );
        }
        for hidden in [
            "src/hidden.rs",
            "nested/hidden.rs",
            "ignored/forced.rs",
            "scratch.tmp",
            "target/hidden.rs",
            ".rift/hidden.rs",
            "too/deep/kept.rs",
        ] {
            assert!(
                !selected.contains(&PathBuf::from(hidden)),
                "{hidden}: {selected:?}"
            );
        }
        let unignored = compare_walks(directory.path(), false);
        assert!(unignored.contains(&PathBuf::from("ignored/forced.rs")));
    }

    #[cfg(unix)]
    #[test]
    fn parallel_and_serial_walk_refuse_symlinks() {
        let directory = fixture();
        let root = directory.path();
        std::os::unix::fs::symlink(root.join("src/lib.rs"), root.join("linked.rs"))
            .expect("file link");
        std::os::unix::fs::symlink(root.join("src"), root.join("linked-dir"))
            .expect("directory link");
        let selected = compare_walks(root, true);
        assert!(!selected.contains(&PathBuf::from("linked.rs")));
        assert!(!selected.contains(&PathBuf::from("linked-dir/lib.rs")));
    }

    #[test]
    fn parallel_and_serial_walk_exclude_linked_worktrees() {
        use rift_history::fixture::{commit_all, git};
        let directory = fixture();
        let root = directory.path();
        commit_all(&root.join("nested"), "nested source");
        commit_all(root, "fixture source");
        git(root, &["worktree", "add", "--detach", "linked", "HEAD"]);
        let selected = compare_walks(root, true);
        assert!(selected.iter().all(|path| !path.starts_with("linked")));
    }

    #[test]
    fn parallel_and_serial_force_inclusion_select_the_same_paths() {
        use crate::workspace::forced_walk;
        use rift_analysis::PathVerdict;
        let directory = fixture();
        let root = directory.path();
        let matcher = Arc::new(
            PathMatcher::build_with_force_include(
                root,
                &[],
                &[],
                &["ignored/*.rs".to_owned(), "target/**".to_owned()],
            )
            .expect("force policy"),
        );
        let builder = forced_walk(root, 8, matcher.force_include_reach(), Arc::clone(&matcher));
        let select = |entry: &DirEntry| {
            Ok(walked_file(root, entry, 8)?
                .filter(|path| matcher.verdict(path) == PathVerdict::ForceIncluded)
                .map(|_| ()))
        };
        let parallel = selected_walk(
            root,
            &builder,
            100,
            0,
            &mut BTreeSet::new(),
            &|| false,
            select,
        )
        .expect("parallel force walk");
        let serial = serial_selected_walk(root, &builder, 100, 0, &|| false, select)
            .expect("serial force walk");
        assert_eq!(parallel, serial);
        assert_eq!(parallel.len(), 1);
        assert_eq!(parallel[0].0, root.join("ignored/forced.rs"));
    }

    #[test]
    fn parallel_projection_preserves_admission_and_error_order() {
        let directory = tempfile::tempdir().expect("projection fixture");
        let root = directory.path();
        fs::write(root.join("a.rs"), "pub fn first() {}").expect("first path");
        fs::write(root.join("b.rs"), "pub fn second() {}").expect("second path");
        let select = |entry: &DirEntry| walked_file(root, entry, 4).map(|path| path.map(|_| ()));
        let project = |path: &Path, ()| {
            if path.file_name() == Some(std::ffi::OsStr::new("b.rs")) {
                return errors::index::workspace_invalid_path().path(path).fail();
            }
            Ok(())
        };
        for (maximum, expected) in [
            (1, errors::index::workspace_too_many_files::SLUG),
            (2, errors::index::workspace_invalid_path::SLUG),
        ] {
            let builder = source_walk_builder(root, 4, None, None, None);
            let error = projected_walk(
                root,
                &builder,
                (maximum, 0),
                &mut BTreeSet::new(),
                &|| false,
                select,
                project,
            )
            .expect_err("ordered refusal");
            assert_eq!(error.slug(), expected);
        }
    }

    #[test]
    fn parallel_walk_preserves_serial_file_and_depth_refusals_and_cancellation() {
        let directory = fixture();
        let root = directory.path();
        for (depth, maximum) in [(1, 100), (8, 1)] {
            let builder = source_walk_builder(root, depth, None, None, None);
            let select = |entry: &DirEntry| {
                let path = walked_file(root, entry, depth)?;
                Ok(path.map(|_| ()))
            };
            let parallel = selected_walk(
                root,
                &builder,
                maximum,
                0,
                &mut BTreeSet::new(),
                &|| false,
                select,
            )
            .expect_err("walk refuses");
            let serial = serial_selected_walk(root, &builder, maximum, 0, &|| false, select)
                .expect_err("serial refuses");
            assert_eq!(parallel.slug(), serial.slug());
            assert_eq!(parallel.to_string(), serial.to_string());
        }
        let builder = source_walk_builder(root, 8, None, None, None);
        let error = selected_walk(
            root,
            &builder,
            WorkspaceIndexLimits::default().files_max(),
            0,
            &mut BTreeSet::new(),
            &|| true,
            |_| Ok(Some(())),
        )
        .expect_err("cancelled");
        assert_eq!(error.slug(), errors::index::workspace_cancelled::SLUG);
    }
}
