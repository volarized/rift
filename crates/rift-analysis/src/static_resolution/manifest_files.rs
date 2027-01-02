//! The captured files that can state a package manifest or a compiler configuration, and
//! what a publication holds of them. The next one reads none of them again while all are
//! the same files.

use std::sync::Arc;

use rift_core::{FileKey, ProjectPath};
use rift_protocol::identity::SymbolNamespace;

use super::external::PackageOwners;
use crate::analyzer::module::typescript::configuration_sources;
use crate::{ModulePlacementInput, PackageSource};

/// Every input of a manifest reader: the files in their captured order, and the selection.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ManifestFiles {
    namespace: SymbolNamespace,
    release: Option<String>,
    source_bytes_max: usize,
    /// How many of `files` are sources of the selection; the others are its context.
    selected: usize,
    missing_installs: std::collections::BTreeSet<String>,
    files: Box<[(ProjectPath, FileKey)]>,
}

impl ManifestFiles {
    /// The files of this selection, or those of `previous` when they are the same. `None`
    /// when one of them has no identity to compare.
    pub(super) fn captured(
        namespace: &ModulePlacementInput<'_>,
        previous: Option<&Arc<Self>>,
    ) -> Option<Arc<Self>> {
        let selected = configuration_sources(namespace.files().iter().copied());
        let context = configuration_sources(namespace.context_sources().iter().copied());
        let count = selected.len();
        let missing_installs = super::external::missing_installs(namespace);
        let files = selected
            .into_iter()
            .chain(context)
            .map(|source: PackageSource<'_>| Some((source.path(), source.identity()?)))
            .collect::<Option<Vec<_>>>()?;
        let source_bytes_max = namespace.syntax().source_bytes_max();
        let same = |held: &&Arc<Self>| {
            held.namespace == *namespace.namespace()
                && held.release.as_deref() == namespace.release_version()
                && held.source_bytes_max == source_bytes_max
                && held.selected == count
                && held.missing_installs == missing_installs
                && held.files.len() == files.len()
                && held
                    .files
                    .iter()
                    .zip(&files)
                    .all(|((path, key), (current, now))| path == *current && key == *now)
        };
        if let Some(held) = previous.filter(same) {
            return Some(Arc::clone(held));
        }
        Some(Arc::new(Self {
            namespace: namespace.namespace().clone(),
            release: namespace.release_version().map(str::to_owned),
            source_bytes_max,
            selected: count,
            missing_installs,
            files: files
                .into_iter()
                .map(|(path, key)| (path.clone(), key.clone()))
                .collect(),
        }))
    }

    pub(super) fn same_owners(&self, other: &Self) -> bool {
        let reads_owners = |(path, _): &&(ProjectPath, FileKey)| {
            matches!(
                path.as_str().rsplit('/').next(),
                Some(
                    "package.json"
                        | "pnpm-workspace.yaml"
                        | ".npmrc"
                        | "pyproject.toml"
                        | "METADATA"
                        | "PKG-INFO"
                )
            )
        };
        self.namespace == other.namespace
            && self.missing_installs == other.missing_installs
            && self.release == other.release
            && self.source_bytes_max == other.source_bytes_max
            && self
                .files
                .iter()
                .filter(reads_owners)
                .eq(other.files.iter().filter(reads_owners))
    }

    fn bytes(&self) -> usize {
        use get_size2::GetSize as _;
        let paths = self.files.iter().map(|(path, _)| path.as_str().len());
        paths
            .fold(
                std::mem::size_of_val(self.files.as_ref()),
                usize::saturating_add,
            )
            .saturating_add(self.missing_installs.get_heap_size())
            .saturating_add(std::mem::size_of::<Self>())
    }
}

/// What a publication read from its manifests, beside the ECMAScript context it holds.
#[derive(Debug)]
pub(super) struct HeldManifests {
    pub(super) files: Arc<ManifestFiles>,
    /// The work of reading the ECMAScript context.
    pub(super) modules_used: usize,
    pub(super) owners: Arc<PackageOwners>,
}

impl HeldManifests {
    pub(super) fn bytes(&self) -> usize {
        self.files.bytes().saturating_add(self.owners.bytes())
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::read::Language;

    use super::*;
    use crate::ExactPackageLimits;

    fn captured(
        files: &[(&str, &str)],
        previous: Option<&Arc<ManifestFiles>>,
    ) -> Option<Arc<ManifestFiles>> {
        let files = files
            .iter()
            .map(|(path, text)| {
                let path = ProjectPath::new(*path).expect("fixture path");
                (path, *text, crate::test_capture::static_key(text))
            })
            .collect::<Vec<_>>();
        let sources = files
            .iter()
            .map(|(path, text, key)| PackageSource::new(path, text).with_identity(key))
            .collect::<Vec<_>>();
        let language = Language::from_identity_segment("typescript").expect("TypeScript");
        let input = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &[],
            &[],
            ExactPackageLimits::new(64, 1 << 20),
        )
        .expect("captured sources");
        ManifestFiles::captured(&input, previous)
    }

    #[test]
    fn a_source_edit_keeps_the_manifest_files_and_a_configuration_edit_does_not() {
        let manifest = ("package.json", "{\"name\":\"tree\"}");
        let first = captured(&[("a.ts", "let a;"), manifest], None).expect("identities");
        let source = captured(
            &[("a.ts", "let b;"), ("b.ts", "let c;"), manifest],
            Some(&first),
        );
        assert!(Arc::ptr_eq(&first, &source.expect("identities")));
        let edits: [&[(&str, &str)]; 3] = [
            &[("a.ts", "let a;"), ("package.json", "{\"name\":\"other\"}")],
            &[("a.ts", "let a;"), ("base", "{}"), manifest],
            &[("a.ts", "let a;")],
        ];
        for files in edits {
            let edited = captured(files, Some(&first)).expect("identities");
            assert!(!Arc::ptr_eq(&first, &edited), "{files:?}");
        }
    }

    #[test]
    fn registry_changes_invalidate_members_but_source_edits_reuse_owners() {
        let root = ("package.json", r#"{"workspaces":["packages/*"]}"#);
        let sources = |text, registry| {
            captured(
                &[root, ("packages/a/main.ts", text), (".npmrc", registry)],
                None,
            )
            .expect("capture")
        };
        let first = sources("let a;", "@kit:registry=https://example.test");
        assert!(first.same_owners(&sources("let b;", "@kit:registry=https://example.test")));
        assert!(!first.same_owners(&sources(
            "let a;",
            "@kit:registry=https://registry.npmjs.org"
        )));
    }
}
