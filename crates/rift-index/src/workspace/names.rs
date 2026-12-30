//! The path a walked file is served under.

use std::borrow::Cow;
#[cfg(any(unix, test))]
use std::fs;
use std::path::{Path, PathBuf};

/// `path` with its part below `root` in Unicode NFC, the form every project path has. A path
/// in that form already, or one outside `root`, stays as it is.
#[must_use]
pub fn composed_below<'path>(root: &Path, path: &'path Path) -> Cow<'path, Path> {
    let relative = path.strip_prefix(root).ok().and_then(Path::to_str);
    match relative.and_then(rift_core::composed) {
        Some(composed) => Cow::Owned(root.join(composed)),
        None => Cow::Borrowed(path),
    }
}

/// The path that serves the entry a walk found at `path`: its spelling in Unicode NFC where
/// that names the same entry, as it does on a file system that takes both spellings for one
/// name. Elsewhere the two are different names, and `path` stays as it is.
pub(super) fn served_path<'path>(root: &Path, path: &'path Path) -> Cow<'path, Path> {
    match composed_below(root, path) {
        Cow::Owned(composed) if names_one_entry(path, &composed) => Cow::Owned(composed),
        _ => Cow::Borrowed(path),
    }
}

/// [`served_path`] of the entry `entry`, which its walk needs no longer.
pub(super) fn into_served_path(root: &Path, entry: ignore::DirEntry) -> PathBuf {
    if let Cow::Owned(composed) = served_path(root, entry.path()) {
        return composed;
    }
    entry.into_path()
}

#[cfg(unix)]
fn names_one_entry(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    let entry = |path| {
        let metadata = fs::symlink_metadata(path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    };
    entry(left).is_some_and(|left| entry(right) == Some(left))
}

/// No other platform Rift runs on has a file system that takes both spellings for one name.
#[cfg(not(unix))]
fn names_one_entry(_left: &Path, _right: &Path) -> bool {
    false
}

/// Whether a project path can spell `path` below `root`. The log names one that it can't.
pub(super) fn is_served(root: &Path, path: &Path) -> bool {
    stored_name(root, path).is_some_and(|name| rift_history::served_name(root, &name).is_some())
}

/// [`is_served`] without a log record, for a path that no selection named.
pub(super) fn is_representable(root: &Path, path: &Path) -> bool {
    stored_name(root, path).is_some_and(|name| rift_core::ProjectPath::stored_text(&name).is_ok())
}

/// The parts of `path` below `root`, joined with `/` on every platform.
fn stored_name(root: &Path, path: &Path) -> Option<Vec<u8>> {
    let parts = path.strip_prefix(root).ok()?.components();
    let parts: Vec<_> = parts
        .map(|part| part.as_os_str().as_encoded_bytes())
        .collect();
    Some(parts.join(&b'/'))
}

#[cfg(test)]
mod tests {
    use rift_core::{ProjectPath, SourceVisibility, TextFileInclusion};

    use super::*;
    use crate::{WorkspaceIndex, WorkspaceIndexLimits, WorkspaceSourcePolicy, capture_changes};

    const DECOMPOSED: &str = "cafe\u{301}";
    const COMPOSED: &str = "caf\u{e9}";

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path().canonicalize().expect("canonical root");
        fs::write(root.join("lib.rs"), "pub fn kept() {}\n").expect("source");
        (directory, root)
    }

    fn indexed(root: &Path, visibility: &SourceVisibility) -> WorkspaceIndex {
        let limits = WorkspaceIndexLimits::default();
        WorkspaceIndex::build(root, limits, visibility, &TextFileInclusion::default())
            .expect("an odd name stops no index")
    }

    fn policy(root: &Path) -> WorkspaceSourcePolicy {
        WorkspaceSourcePolicy::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("source policy")
    }

    fn source_paths(index: &WorkspaceIndex) -> Vec<&str> {
        index.files().map(|file| file.path().as_str()).collect()
    }

    /// Whether the file system of `root` takes both spellings for one name.
    fn takes_both_spellings(root: &Path) -> bool {
        root.join(DECOMPOSED).exists() && root.join(COMPOSED).exists()
    }

    #[test]
    fn a_name_no_project_path_spells_is_not_visible() {
        let (_directory, root) = workspace();
        let policy = policy(&root);
        assert!(policy.visible(&root.join("other.rs")));
        assert!(policy.may_include_descendant(&root));
        for name in ["tab\there.rs", "line\nbreak.rs", "folder\t/inner.rs"] {
            assert!(!policy.visible(&root.join(name)), "{name:?}");
        }
        assert!(!policy.may_include_descendant(&root.join("folder\t")));
    }

    #[test]
    fn a_decomposed_name_is_served_where_both_spellings_name_one_file() {
        let (_directory, root) = workspace();
        let folder = root.join(DECOMPOSED);
        fs::create_dir(&folder).expect("folder");
        fs::write(folder.join(".gitignore"), "hidden.rs\n").expect("ignore file");
        fs::write(folder.join("hidden.rs"), "pub fn hidden() {}\n").expect("ignored source");
        fs::write(
            folder.join(format!("{DECOMPOSED}.rs")),
            "pub fn accent() {}\n",
        )
        .expect("source");

        let index = indexed(&root, &SourceVisibility::default());

        let accent = format!("{COMPOSED}/{COMPOSED}.rs");
        let mut expected = vec!["lib.rs"];
        if takes_both_spellings(&root) {
            expected.insert(0, &accent);
        }
        assert_eq!(source_paths(&index), expected);
        let policy = policy(&root);
        let event = policy.project_path(&folder.join(format!("{DECOMPOSED}.rs")));
        assert_eq!(event, ProjectPath::new(accent.as_str()).ok());
        let listed = policy.visible_paths().expect("visible paths");
        assert!(
            expected
                .iter()
                .all(|path| { listed.contains(&ProjectPath::new(*path).expect("served path")) })
        );
        let capture = capture_changes(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &index,
        )
        .expect("capture");
        assert!(capture.changes().is_empty(), "{capture:?}");
    }

    #[cfg(unix)]
    #[test]
    fn one_odd_name_leaves_every_other_file_served() {
        let (_directory, root) = workspace();
        let odd = [
            "back\\slash.rs",
            "tab\there.rs",
            "line\nbreak.txt",
            "c:notes.py",
        ];
        for name in odd {
            fs::write(root.join(name), "pub fn odd() {}\n").expect("odd file");
        }
        fs::create_dir(root.join("odd\\folder")).expect("odd folder");
        fs::write(root.join("odd\\folder/inner.rs"), "pub fn inner() {}\n").expect("inner file");

        let index = indexed(&root, &SourceVisibility::default());

        assert_eq!(source_paths(&index), ["lib.rs"]);
        let visible = policy(&root).visible_paths().expect("visible paths");
        assert_eq!(visible, [ProjectPath::new("lib.rs").expect("path")]);
        let forced = SourceVisibility::default().with_force_include(vec!["**".to_owned()]);
        assert_eq!(source_paths(&indexed(&root, &forced)), ["lib.rs"]);
        let extra = index
            .force_include_files(&["**".to_owned()], 10)
            .expect("the request reads the other files");
        assert!(extra.is_empty());
        let capture = capture_changes(
            &root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &index,
        )
        .expect("capture");
        assert!(capture.changes().is_empty(), "{capture:?}");
    }

    /// An odd file that appears moves the metadata of its folder. The retained selection
    /// still stands, so an edit beside it costs no walk.
    #[cfg(unix)]
    #[test]
    fn an_odd_file_that_appears_keeps_the_retained_selection() {
        use crate::LastCapture;

        let (_directory, root) = workspace();
        if !crate::capture::supports_stat_reuse(&root) {
            eprintln!("skipped: the file system has no verified status change time");
            return;
        }
        let limits = WorkspaceIndexLimits::default();
        let index = indexed(&root, &SourceVisibility::default());
        let recapture = |last: &LastCapture| {
            last.recapture_selected_cancellable(&root, limits, &index, &|| false)
                .expect("recapture")
        };
        let capture = || {
            crate::capture_changes_with_languages(
                &root,
                limits,
                &SourceVisibility::default(),
                (
                    &TextFileInclusion::default(),
                    &rift_core::LanguageFileSelections::default(),
                ),
                &index,
                &LastCapture::default(),
            )
            .expect("capture")
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut last = capture().1;
        while recapture(&last).is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "no selection is retained"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
            last = capture().1;
        }
        fs::write(root.join("back\\slash.rs"), "pub fn odd() {}\n").expect("odd file");
        let (tree, _) = recapture(&last).expect("the selection still stands");
        assert!(tree.changes().is_empty(), "{tree:?}");
    }
}
