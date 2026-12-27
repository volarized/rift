//! What an edit of the Cargo manifests, or of the files Cargo finds targets in, changes
//! for the static resolution.
//!
//! This is the whole interface between the held manifests ([`super::manifests`]) and the
//! steps that ask about crates: a step that asked about a package runs again when the
//! package is in [`ManifestChanges::packages`], and one that asked about a crate root when
//! the root is in [`ManifestChanges::roots`]. The conditional items a file admits are
//! compared with the file itself.

use std::collections::{BTreeMap, BTreeSet};

use super::CargoTarget;
use super::manifests::CargoManifests;

/// The crate roots of the targets other than libraries, by path.
pub(crate) type CargoTargets = BTreeMap<String, CargoTarget>;

/// The differences between the manifests and targets of two publications.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ManifestChanges {
    packages: BTreeSet<String>,
    roots: BTreeSet<String>,
}

impl ManifestChanges {
    /// The differences between two sets of manifests. Only the manifests with another file
    /// identity are compared.
    pub(crate) fn between(held: &CargoManifests, current: &CargoManifests) -> Self {
        let mut changes = Self::default();
        if std::ptr::eq(held, current) {
            return changes;
        }
        let directories = held
            .directories()
            .chain(current.directories())
            .collect::<BTreeSet<_>>();
        for &directory in &directories {
            if held.states_the_same(current, directory) {
                continue;
            }
            changes.packages.insert(directory.to_owned());
            let library = |manifests: &CargoManifests| {
                let (package, name, root) = manifests.at(directory)?.library()?;
                Some((root?, package, name))
            };
            let (before, now) = (library(held), library(current));
            if before != now {
                let libraries = before.into_iter().chain(now);
                changes.roots.extend(libraries.map(|(root, _, _)| root));
            }
        }
        // A member inherits dependencies and its edition from its workspace.
        let members = directories
            .iter()
            .filter(|directory| {
                let before = held.workspace_of(directory);
                before != current.workspace_of(directory)
                    || before.is_some_and(|workspace| changes.packages.contains(workspace))
            })
            .map(|directory| (*directory).to_owned())
            .collect::<Vec<_>>();
        changes.packages.extend(members);
        changes
    }

    /// Adds the roots of the targets that differ: an edit of `tests/new.rs` can add one
    /// without an edit of a manifest.
    #[must_use]
    pub(crate) fn with_targets(mut self, held: &CargoTargets, current: &CargoTargets) -> Self {
        let differing = held
            .keys()
            .chain(current.keys())
            .filter(|root| held.get(*root) != current.get(*root));
        self.roots.extend(differing.cloned());
        self
    }

    /// The folders of the manifests that were added or removed or state something else,
    /// and of the packages whose workspace did.
    pub(crate) const fn packages(&self) -> &BTreeSet<String> {
        &self.packages
    }

    /// The crate roots that were added or removed, or whose crate name, package or kind
    /// differs.
    pub(crate) const fn roots(&self) -> &BTreeSet<String> {
        &self.roots
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::ProjectPath;

    use super::*;
    use crate::{ModulePlacementInput, PackageSource};

    const ROOT: (&str, &str) = (
        "Cargo.toml",
        "[workspace]\nmembers = ['one', 'two']\n[workspace.dependencies]\none = { path = 'one' }\n",
    );
    const ONE: (&str, &str) = (
        "one/Cargo.toml",
        "[package]\nname = 'one'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
    );
    const TWO: (&str, &str) = (
        "two/Cargo.toml",
        "[package]\nname = 'two'\nversion = '0.1.0'\nedition = '2021'\n[dependencies]\none.workspace = true\n",
    );

    fn manifests(texts: &[(&str, &str)]) -> Arc<CargoManifests> {
        let captured = texts
            .iter()
            .map(|(path, text)| {
                let path = ProjectPath::new(*path).expect("manifest path");
                (path, *text, crate::test_capture::captured_key(text))
            })
            .collect::<Vec<_>>();
        let sources = captured
            .iter()
            .map(|(path, text, key)| PackageSource::new(path, text).with_identity(key))
            .collect::<Vec<_>>();
        let language = rift_syntax::ShippedLanguage::Rust.language();
        let input = ModulePlacementInput::project(
            &rift_protocol::identity::SymbolNamespace::Local,
            &language,
            &[],
            &sources,
            &[],
            crate::ExactPackageLimits::new(10, 65_536),
        )
        .expect("captured manifests");
        CargoManifests::updated(None, &input)
    }

    fn names(rows: &BTreeSet<String>) -> Vec<&str> {
        rows.iter().map(String::as_str).collect()
    }

    #[test]
    fn a_comment_changes_nothing() {
        let commented = format!("# A comment.\n{}", ONE.1);
        let changes = ManifestChanges::between(
            &manifests(&[ROOT, ONE, TWO]),
            &manifests(&[ROOT, (ONE.0, &commented), TWO]),
        );
        assert_eq!(names(changes.packages()), Vec::<&str>::new());
        assert_eq!(names(changes.roots()), Vec::<&str>::new());
    }

    #[test]
    fn a_feature_changes_its_package_alone() {
        let featured = ONE
            .1
            .replace("extra = []", "extra = []\ndefault = ['extra']");
        let changes = ManifestChanges::between(
            &manifests(&[ROOT, ONE, TWO]),
            &manifests(&[ROOT, (ONE.0, &featured), TWO]),
        );
        assert_eq!(names(changes.packages()), ["one"]);
        assert_eq!(names(changes.roots()), Vec::<&str>::new());
    }

    #[test]
    fn a_workspace_changes_the_packages_that_inherit_from_it() {
        let moved = ROOT.1.replace("path = 'one'", "path = 'other'");
        let changes = ManifestChanges::between(
            &manifests(&[ROOT, ONE, TWO]),
            &manifests(&[(ROOT.0, &moved), ONE, TWO]),
        );
        assert_eq!(names(changes.packages()), ["", "one", "two"]);
    }

    #[test]
    fn a_new_package_changes_itself_and_its_root() {
        let nested = (
            "one/nested/Cargo.toml",
            "[package]\nname = 'nested'\nversion = '0.1.0'\n",
        );
        let changes = ManifestChanges::between(
            &manifests(&[ROOT, ONE, TWO]),
            &manifests(&[ROOT, ONE, nested, TWO]),
        );
        assert_eq!(names(changes.packages()), ["one/nested"]);
        assert_eq!(names(changes.roots()), ["one/nested/src/lib.rs"]);
    }

    #[test]
    fn a_new_target_file_changes_its_root_alone() {
        let target = |package: &str| CargoTarget {
            package: package.to_owned(),
            crates: BTreeSet::from(["new".to_owned()]),
            development: true,
        };
        let held = CargoTargets::from([("one/tests/old.rs".to_owned(), target("one"))]);
        let mut current = CargoTargets::from([("one/tests/old.rs".to_owned(), target("one"))]);
        current.insert("one/tests/new.rs".to_owned(), target("one"));
        let changes = ManifestChanges::default().with_targets(&held, &current);
        assert_eq!(names(changes.packages()), Vec::<&str>::new());
        assert_eq!(names(changes.roots()), ["one/tests/new.rs"]);
    }
}
