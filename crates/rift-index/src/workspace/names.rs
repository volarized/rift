//! The path a walked file is served under.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

/// `path` with its part below `root` in Unicode NFC, the form every project path has. A path
/// in that form already, or one outside `root`, stays as it is.
#[must_use]
pub fn composed_below<'path>(root: &Path, path: &'path Path) -> Cow<'path, Path> {
    let Some(relative) = path.strip_prefix(root).ok().and_then(Path::to_str) else {
        return Cow::Borrowed(path);
    };
    let Some(composed) = rift_core::composed(relative) else {
        return Cow::Borrowed(path);
    };
    let separator = std::path::MAIN_SEPARATOR;
    if composed
        .split(separator)
        .zip(relative.split(separator))
        .any(|(served, stored)| served != stored && served.is_ascii())
    {
        return Cow::Borrowed(path);
    }
    Cow::Owned(root.join(composed))
}

/// Sparse directory listings for direct requests that have no discovered file record.
/// Only a failed exact lookup needs these. One request for several files shares them.
#[derive(Debug, Default)]
pub struct StoredNames {
    folders: std::collections::BTreeMap<PathBuf, std::collections::BTreeMap<String, Vec<String>>>,
    entries: usize,
}

impl StoredNames {
    /// Resolve a missing exact address. Both folders of a pair may contain files.
    /// Compare complete relative paths in the same order as the walk.
    ///
    /// # Errors
    /// Refuses a cancelled lookup or one past the workspace file bound.
    pub fn alternative(
        &mut self,
        root: &Path,
        path: &str,
        limit: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<PathBuf>, rift_error::RiftError> {
        if path.is_ascii() || rift_core::ProjectPath::new(path).is_err() {
            return Ok(None);
        }
        let mut parents = vec![root.to_path_buf()];
        let mut components = path.split('/').peekable();
        while let Some(part) = components.next() {
            let mut next = Vec::new();
            for parent in parents {
                if cancelled() {
                    return rift_error::errors::server::read_cancelled().fail();
                }
                if !part.is_ascii() && !self.folders.contains_key(&parent) {
                    let mut names = std::collections::BTreeMap::<String, Vec<String>>::new();
                    let Ok(entries) = fs::read_dir(&parent) else {
                        continue;
                    };
                    let mut added = 0_usize;
                    for entry in entries {
                        if cancelled() {
                            return rift_error::errors::server::read_cancelled().fail();
                        }
                        let Some(name) = entry
                            .ok()
                            .and_then(|entry| entry.file_name().into_string().ok())
                        else {
                            continue;
                        };
                        if name.is_ascii() {
                            continue;
                        }
                        added += 1;
                        if self.entries.saturating_add(added) > limit {
                            return rift_error::errors::index::workspace_too_many_files()
                                .path(&parent)
                                .field(super::SOURCE_FILES_FIELD)
                                .observed(self.entries.saturating_add(added))
                                .maximum(limit)
                                .fail();
                        }
                        let served =
                            rift_history::served_form(&name).unwrap_or_else(|| name.clone());
                        names.entry(served).or_default().push(name);
                    }
                    self.entries += added;
                    self.folders.insert(parent.clone(), names);
                }
                let listed = self.folders.get(&parent).and_then(|names| names.get(part));
                let candidates = listed
                    .into_iter()
                    .flatten()
                    .map(String::as_str)
                    .chain(part.is_ascii().then_some(part));
                for name in candidates {
                    if cancelled() {
                        return rift_error::errors::server::read_cancelled().fail();
                    }
                    let candidate = parent.join(name);
                    if fs::symlink_metadata(&candidate).is_ok_and(|entry| {
                        if components.peek().is_some() {
                            entry.is_dir()
                        } else {
                            entry.is_file() || entry.is_dir()
                        }
                    }) {
                        next.push(candidate);
                    }
                }
            }
            parents = next;
        }
        let exact = root.join(path);
        Ok(parents
            .into_iter()
            .min_by(|a, b| (a != &exact, a).cmp(&(b != &exact, b))))
    }
}

/// Whether a project path can spell `path` below `root`. The log names one that it can't.
pub(super) fn is_served(root: &Path, path: &Path) -> bool {
    stored_bytes(root, path).is_some_and(|name| rift_history::served_name(root, &name).is_some())
}

/// [`is_served`] without a log record, for a path that no selection named.
pub(super) fn is_representable(root: &Path, path: &Path) -> bool {
    stored_bytes(root, path).is_some_and(|name| rift_core::ProjectPath::stored_text(&name).is_ok())
}

/// The parts of `path` below `root`, joined with `/` on every platform.
fn stored_bytes(root: &Path, path: &Path) -> Option<Vec<u8>> {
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

    #[test]
    fn a_direct_lookup_uses_the_listed_case() {
        let (_directory, root) = workspace();
        let lower = format!("{DECOMPOSED}.rs");
        fs::write(root.join(&lower), "stored").expect("source");
        let mut names = StoredNames::default();
        let lookup = |names: &mut StoredNames, path: &str| {
            names
                .alternative(&root, path, 100, &|| false)
                .expect("lookup")
        };
        assert_eq!(lookup(&mut names, "café.rs"), Some(root.join(&lower)));
        assert_eq!(lookup(&mut names, "CAFÉ.rs"), None);
        assert_eq!(names.folders.len(), 1);
    }

    #[test]
    fn one_cancellable_listing_serves_many_direct_reads() {
        let (_directory, root) = workspace();
        for n in 0..64 {
            fs::write(root.join(format!("{DECOMPOSED}{n}.rs")), "file").expect("source");
        }
        let mut names = StoredNames::default();
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() >= 5
        };
        let failure = names
            .alternative(&root, "café0.rs", 100, &cancelled)
            .expect_err("interrupted listing");
        assert_eq!(
            failure.slug(),
            rift_error::errors::server::read_cancelled::SLUG
        );
        assert!(names.folders.is_empty());
        for n in 0..64 {
            let found = names
                .alternative(&root, &format!("café{n}.rs"), 100, &|| false)
                .expect("lookup");
            assert_eq!(found, Some(root.join(format!("{DECOMPOSED}{n}.rs"))));
        }
        assert_eq!(names.folders.len(), 1);
        assert_eq!(names.entries, 64);
    }

    #[test]
    fn git_ignores_the_listed_name_and_rift_matches_the_address() {
        let (_directory, root) = workspace();
        let stored = format!("{DECOMPOSED}.rs");
        fs::write(root.join(&stored), "pub fn leaf() {}").expect("source");
        let served = "café.rs";
        for (rule, visible) in [
            (format!("/{stored}\n"), false),
            (format!("/{served}\n"), true),
        ] {
            fs::write(root.join(".gitignore"), rule).expect("rule");
            let index = indexed(&root, &SourceVisibility::default());
            assert_eq!(source_paths(&index).contains(&served), visible);
            let policy = policy(&root);
            assert_eq!(policy.visible(&root.join(&stored)), visible);
            assert_eq!(policy.source_bytes(served).is_ok(), visible);
            let single = WorkspaceSourcePolicy::for_source(
                &root,
                WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                served,
            )
            .expect("single");
            assert_eq!(single.source_bytes(served).is_ok(), visible);
        }
        let visibility = SourceVisibility::new(Vec::new(), vec![served.to_owned()], true);
        assert!(!source_paths(&indexed(&root, &visibility)).contains(&served));
    }

    #[test]
    fn distinct_folders_compete_only_at_a_complete_file_path() {
        let (_directory, root) = workspace();
        let left = root.join(DECOMPOSED);
        let right = root.join(COMPOSED);
        fs::create_dir(&left).expect("stored folder");
        fs::create_dir_all(&right).expect("composed folder");
        fs::write(left.join("two.rs"), "pub fn two() {}").expect("second");
        fs::write(right.join("one.rs"), "pub fn one() {}").expect("first");
        fs::write(left.join("both.rs"), "pub fn earlier() {}").expect("duplicate");
        fs::write(right.join("both.rs"), "pub fn preferred() {}").expect("preferred");
        let index = indexed(&root, &SourceVisibility::default());
        let access = policy(&root);
        assert_eq!(index.files().len(), 4);
        for (name, function) in [("one", "one"), ("two", "two"), ("both", "preferred")] {
            let path = ProjectPath::new(format!("{COMPOSED}/{name}.rs")).expect("served path");
            let file = index.file(&path).expect("both folders contribute");
            assert_eq!(file.source(), format!("pub fn {function}() {{}}"));
            assert_eq!(
                access.source_bytes(path.as_str()).expect("read").0,
                file.source().as_bytes()
            );
        }
    }

    #[test]
    fn a_case_insensitive_hit_cannot_redirect_a_source() {
        let (_directory, root) = workspace();
        let stored = root.join(format!("{DECOMPOSED}.rs"));
        fs::write(&stored, "pub fn lower() {}").expect("lower");
        let upper = root.join("CAFÉ.rs");
        if !upper.exists() {
            fs::write(&upper, "pub fn upper() {}").expect("upper");
        }
        let access = policy(&root);
        let index = indexed(&root, &SourceVisibility::default());
        let path = ProjectPath::new("café.rs").expect("address");
        assert_eq!(
            access.source_bytes(path.as_str()).expect("lower").0,
            b"pub fn lower() {}"
        );
        if index.files().len() == 3 {
            assert_eq!(
                access.source_bytes("CAFÉ.rs").expect("upper").0,
                b"pub fn upper() {}"
            );
        } else {
            assert!(access.source_bytes("CAFÉ.rs").is_err());
        }
        fs::write(&stored, "pub fn changed_lower() {}").expect("edit");
        let observed = index.observed_record(&access, &path).expect("observed");
        assert!(observed.is_some());
        assert_ne!(observed, index.record(&path));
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
    fn a_decomposed_name_is_served_under_its_composed_path() {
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
        // Even on a normalizing file system, only the listed components open here.
        let listed = StoredNames::default()
            .alternative(&root, &accent, 100, &|| false)
            .expect("lookup");
        assert_eq!(listed, Some(folder.join(format!("{DECOMPOSED}.rs"))));
        let served = ProjectPath::new(&accent).expect("address");
        assert_eq!(
            index.file(&served).expect("indexed").path().stored_name(),
            format!("{DECOMPOSED}/{DECOMPOSED}.rs")
        );
        let expected = [accent.as_str(), "lib.rs"];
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
