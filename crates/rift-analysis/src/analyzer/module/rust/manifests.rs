//! The Cargo manifests of one publication: found once, each parsed once, and held for the
//! next publication under its captured file identity.
//!
//! Every reader of a manifest takes it from here. Two manifests count as equal when they
//! state the same for the namespaces and the static resolution, so a comment, another
//! order of keys, a version or a description changes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_core::{FileKey, ProjectPath};
use rift_protocol::retained_arc_material;

use serde::Deserialize as _;

use super::RuntimeCargoMetadata;
use super::configuration::{Configurations, ManifestConfiguration, package_configurations};
use crate::{ModulePlacementInput, PackageSource};

mod conflicts;
mod recovery;
mod statements;

const MANIFEST: &str = "Cargo.toml";

/// Keys of a manifest no reader takes a fact from. A key that is missing here only makes
/// two manifests differ that could count as equal.
const UNREAD_SECTIONS: [&str; 3] = ["badges", "lints", "profile"];
const UNREAD_PACKAGE_KEYS: [&str; 16] = [
    "authors",
    "categories",
    "description",
    "documentation",
    "exclude",
    "homepage",
    "include",
    "keywords",
    "license",
    "license-file",
    "metadata",
    "publish",
    "readme",
    "repository",
    "rust-version",
    "version",
];
const UNREAD_DEPENDENCY_KEYS: [&str; 4] = [
    "version",
    "features",
    "default-features",
    "default_features",
];
const DEPENDENCY_SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// One captured manifest with what its text states.
#[derive(Debug)]
pub(crate) struct CargoManifest {
    path: ProjectPath,
    identity: Option<FileKey>,
    /// The line of the first syntax error, counted from 1.
    error_line: Option<usize>,
    /// The parsed text, or what [`recovery`] reads from one with a syntax error; `None` when it
    /// exceeds the source bound.
    table: Option<toml::Table>,
    /// Its package and library, `None` when these keys do not have Cargo's form.
    metadata: Option<RuntimeCargoMetadata>,
}

impl CargoManifest {
    fn read(source: &PackageSource<'_>, source_bytes_max: usize) -> Self {
        let text = Some(source.text()).filter(|text| text.len() <= source_bytes_max);
        let (table, error_line) = text.map(table_of).unzip();
        let error_line = error_line.flatten();
        if let Some(line) = error_line {
            rift_tracing::warn!(
                component = "analysis",
                operation = "analysis.rust_manifest",
                path = %source.path(),
                line,
                "Read a Cargo manifest with a syntax error"
            );
        }
        Self {
            path: source.path().clone(),
            identity: source.identity().cloned(),
            error_line,
            metadata: table.as_ref().and_then(metadata),
            table,
        }
    }

    pub(crate) const fn path(&self) -> &ProjectPath {
        &self.path
    }

    pub(crate) const fn identity(&self) -> Option<&FileKey> {
        self.identity.as_ref()
    }

    /// The folder of the manifest, empty at the root.
    pub(crate) fn directory(&self) -> &str {
        manifest_directory(self.path.as_str()).unwrap_or_default()
    }

    pub(crate) const fn table(&self) -> Option<&toml::Table> {
        self.table.as_ref()
    }

    pub(super) const fn metadata(&self) -> Option<&RuntimeCargoMetadata> {
        self.metadata.as_ref()
    }

    /// The package name, library crate name, and library root path the manifest declares.
    pub(crate) fn library(&self) -> Option<(String, String, Option<String>)> {
        super::library_target(self.directory(), self.metadata()?)
    }

    pub(crate) const fn error_line(&self) -> Option<usize> {
        self.error_line
    }

    /// The line of the syntax error that can hide the name of the crate.
    pub(crate) fn unnamed_error_line(&self) -> Option<usize> {
        let is_package = self
            .table()
            .is_some_and(|table| table.contains_key("package") || !table.contains_key("workspace"));
        self.error_line
            .filter(|_| is_package && self.library().is_none())
    }

    pub(super) fn declares_workspace(&self) -> bool {
        self.table()
            .is_some_and(|table| table.contains_key("workspace"))
    }

    /// Whether both state the same to every reader.
    fn agrees(&self, other: &Self) -> bool {
        self.path == other.path
            && (self.table == other.table
                || self.table().map(read_rows) == other.table().map(read_rows))
    }

    fn heap_bytes(&self) -> usize {
        self.path
            .as_str()
            .len()
            .saturating_add(self.table().map_or(0, table_bytes))
    }
}

/// What the manifest `text` states, with the line of its first syntax error.
fn table_of(text: &str) -> (toml::Table, Option<usize>) {
    match toml::from_str(text) {
        Ok(table) => (table, None),
        Err(error) => (recovery::read(text), Some(first_line(text, &error))),
    }
}

/// The package and library in `table`, `None` when these keys do not have Cargo's form.
fn metadata(table: &toml::Table) -> Option<RuntimeCargoMetadata> {
    let lib = table
        .get("lib")
        .map(|value| super::CargoLibrary::deserialize(value.clone()))
        .transpose()
        .ok()?;
    let package = if let Some(value) = table.get("package") {
        let mut package = value.clone();
        if lib.is_some() {
            // Cargo consults autolib only when discovering a library.
            package.as_table_mut()?.remove("autolib");
        }
        Some(super::RuntimeCargoPackage::deserialize(package).ok()?)
    } else {
        None
    };
    Some(RuntimeCargoMetadata { package, lib })
}

/// The package and library that the manifest `text` states, as [`CargoManifest::metadata`] has
/// them.
pub(super) fn metadata_of(text: &str) -> Option<RuntimeCargoMetadata> {
    metadata(&table_of(text).0)
}

/// Whether a syntax error hides `value`.
pub(super) fn is_unread(value: &toml::Value) -> bool {
    *value == recovery::UNREAD
}

/// The line of `text` where `error` begins, counted from 1.
fn first_line(text: &str, error: &toml::de::Error) -> usize {
    let start = error.span().map_or(0, |span| span.start);
    let above = text.get(..start).unwrap_or_default();
    above.matches('\n').count().saturating_add(1)
}

/// The folder of the manifest at `path`; `None` for any other file.
fn manifest_directory(path: &str) -> Option<&str> {
    if path == MANIFEST {
        return Some("");
    }
    path.strip_suffix(MANIFEST)?.strip_suffix('/')
}

/// `manifest` without the keys no reader takes a fact from.
fn read_rows(manifest: &toml::Table) -> toml::Table {
    let mut rows = manifest.clone();
    let without = |rows: &mut toml::Table, keys: &[&str]| {
        for key in keys {
            rows.remove(*key);
        }
    };
    without(&mut rows, &UNREAD_SECTIONS);
    if let Some(toml::Value::Table(package)) = rows.get_mut("package") {
        without(package, &UNREAD_PACKAGE_KEYS);
    }
    read_dependencies(&mut rows);
    if let Some(toml::Value::Table(targets)) = rows.get_mut("target") {
        for (_, target) in targets {
            if let toml::Value::Table(target) = target {
                read_dependencies(target);
            }
        }
    }
    if let Some(toml::Value::Table(workspace)) = rows.get_mut("workspace") {
        without(workspace, &["lints", "metadata"]);
        if let Some(toml::Value::Table(package)) = workspace.get_mut("package") {
            without(package, &UNREAD_PACKAGE_KEYS);
        }
        read_dependencies(workspace);
    }
    rows
}

/// The one dependency whose version is read: `cfg_if` names the conditional item chain of
/// the 1.x crate alone.
const VERSIONED_DEPENDENCY: &str = "cfg-if";

/// Leaves of each dependency of `table` what names its package. A bare version names the
/// same package as a table without a key does. [`VERSIONED_DEPENDENCY`] stays whole.
fn read_dependencies(table: &mut toml::Table) {
    for section in DEPENDENCY_SECTIONS {
        let Some(toml::Value::Table(dependencies)) = table.get_mut(section) else {
            continue;
        };
        for (name, dependency) in dependencies {
            match dependency {
                _ if name.as_str() == VERSIONED_DEPENDENCY => {}
                toml::Value::String(_) => *dependency = toml::Value::Table(toml::Table::new()),
                toml::Value::Table(dependency) => {
                    for key in UNREAD_DEPENDENCY_KEYS {
                        dependency.remove(key);
                    }
                }
                _ => {}
            }
        }
    }
}

fn table_bytes(table: &toml::Table) -> usize {
    table.iter().fold(0, |bytes, (key, value)| {
        bytes
            .saturating_add(size_of::<(String, toml::Value)>())
            .saturating_add(key.len())
            .saturating_add(value_bytes(value))
    })
}

fn value_bytes(value: &toml::Value) -> usize {
    match value {
        toml::Value::String(text) => text.len(),
        toml::Value::Array(values) => values
            .iter()
            .map(|value| size_of::<toml::Value>().saturating_add(value_bytes(value)))
            .fold(0, usize::saturating_add),
        toml::Value::Table(table) => table_bytes(table),
        _ => 0,
    }
}

/// The manifests of one publication in input order, with the configuration each package
/// gives its conditional items.
#[derive(Debug, Default)]
pub(crate) struct CargoManifests {
    manifests: Vec<Arc<CargoManifest>>,
    names: BTreeSet<String>,
    /// Manifest position, first error line and whether that error can hide a crate.
    errors: Vec<(usize, usize, bool)>,
    /// The place of each manifest in `manifests`, by its folder.
    places: BTreeMap<String, usize>,
    /// The configuration of each folder with a package; `None` where the manifest leaves
    /// it unknown.
    configurations: BTreeMap<String, Option<Arc<ManifestConfiguration>>>,
}

impl PartialEq for CargoManifests {
    fn eq(&self, other: &Self) -> bool {
        self.manifests.len() == other.manifests.len()
            && self
                .manifests
                .iter()
                .zip(&other.manifests)
                .all(|(one, other)| Arc::ptr_eq(one, other) || one.agrees(other))
    }
}

impl CargoManifests {
    /// The manifests of `input`. Those `previous` holds under the same file identity are
    /// not parsed again; both publications are of one workspace.
    pub(crate) fn updated(
        previous: Option<&Arc<Self>>,
        input: &ModulePlacementInput<'_>,
    ) -> Arc<Self> {
        let source_bytes_max = input.syntax().source_bytes_max();
        let mut updated = Self::default();
        for source in input.files().iter().chain(input.context_sources()) {
            let Some(directory) = manifest_directory(source.path().as_str()) else {
                continue;
            };
            let held = previous
                .and_then(|previous| previous.held(directory))
                .filter(|held| held.identity.is_some() && held.identity() == source.identity());
            let manifest = held.map_or_else(
                || Arc::new(CargoManifest::read(source, source_bytes_max)),
                Arc::clone,
            );
            updated
                .places
                .insert(directory.to_owned(), updated.manifests.len());
            updated.manifests.push(manifest);
        }
        if let Some(previous) = previous
            && previous.manifests.len() == updated.manifests.len()
            && previous
                .manifests
                .iter()
                .zip(&updated.manifests)
                .all(|(held, current)| Arc::ptr_eq(held, current))
        {
            return Arc::clone(previous);
        }
        updated.names = crate::static_resolution::registry_crates(&updated);
        for (index, manifest) in updated.manifests.iter().enumerate() {
            if let Some((_, name, _)) = manifest.library() {
                updated.names.insert(name);
            }
            if let Some(line) = manifest.error_line() {
                updated
                    .errors
                    .push((index, line, manifest.unnamed_error_line().is_some()));
            }
        }
        updated.configurations =
            package_configurations(input.namespace(), &updated, previous.map(Arc::as_ref));
        Arc::new(updated)
    }

    pub(crate) fn knows_crate(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub(crate) fn errors(&self) -> impl Iterator<Item = (&ProjectPath, usize, bool)> {
        self.errors
            .iter()
            .map(|&(i, line, unnamed)| (self.manifests[i].path(), line, unnamed))
    }

    pub(crate) fn same_package_configuration(&self, other: &Self, directory: &str) -> bool {
        self.configurations.get(directory) == other.configurations.get(directory)
    }

    fn held(&self, directory: &str) -> Option<&Arc<CargoManifest>> {
        self.manifests.get(*self.places.get(directory)?)
    }

    /// The manifest in `directory`.
    pub(crate) fn at(&self, directory: &str) -> Option<&CargoManifest> {
        self.held(directory).map(Arc::as_ref)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &CargoManifest> {
        self.manifests.iter().map(Arc::as_ref)
    }

    pub(super) const fn configurations(
        &self,
    ) -> &BTreeMap<String, Option<Arc<ManifestConfiguration>>> {
        &self.configurations
    }

    /// Whether `other` holds the very manifest this holds in `directory`.
    pub(super) fn shares(&self, other: &Self, directory: &str) -> bool {
        self.held(directory)
            .zip(other.held(directory))
            .is_some_and(|(one, other)| Arc::ptr_eq(one, other))
    }

    /// Whether the manifests in `directory` state the same, or neither publication has one.
    pub(super) fn states_the_same(&self, other: &Self, directory: &str) -> bool {
        match (self.held(directory), other.held(directory)) {
            (Some(one), Some(other)) => Arc::ptr_eq(one, other) || one.agrees(other),
            (None, None) => true,
            _ => false,
        }
    }

    pub(super) fn directories(&self) -> impl Iterator<Item = &str> {
        self.places.keys().map(String::as_str)
    }

    /// The folder of the workspace the package in `directory` belongs to.
    pub(super) fn workspace_of(&self, directory: &str) -> Option<&str> {
        let manifest = self.at(directory)?;
        let package = manifest.table()?.get("package")?.as_table()?;
        let (workspace, _) = Configurations::workspace_edition(
            manifest.directory(),
            package,
            self,
            // The ancestor walk removes one path segment per step, under the source path
            // bound.
            &mut || {},
        );
        workspace.map(|(directory, _)| directory)
    }

    pub(crate) fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let rows = self
            .places
            .keys()
            .chain(self.configurations.keys())
            .map(|directory| {
                directory
                    .len()
                    .saturating_add(size_of::<(String, Option<Arc<ManifestConfiguration>>)>())
            })
            .fold(0, usize::saturating_add);
        let rows = self
            .names
            .iter()
            .fold(rows, |sum, name| {
                sum.saturating_add(size_of::<String>())
                    .saturating_add(name.capacity())
            })
            .saturating_add(
                self.errors
                    .capacity()
                    .saturating_mul(size_of::<(usize, usize, bool)>()),
            );
        let (configurations, tracker) = self.configurations.values().flatten().fold(
            (0_usize, tracker),
            |(bytes, tracker), configuration| {
                let (held, tracker) =
                    retained_arc_material(configuration, tracker, |configuration, tracker| {
                        (configuration.heap_bytes(), tracker)
                    });
                (bytes.saturating_add(held), tracker)
            },
        );
        self.manifests.iter().fold(
            (rows.saturating_add(configurations), tracker),
            |(bytes, tracker), manifest| {
                let (held, tracker) =
                    retained_arc_material(manifest, tracker, |manifest, tracker| {
                        (manifest.heap_bytes(), tracker)
                    });
                (
                    bytes
                        .saturating_add(held)
                        .saturating_add(size_of::<Arc<CargoManifest>>()),
                    tracker,
                )
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WRITTEN: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
                           [dependencies]\nshapes = { path = '../shapes', version = '1' }\n\
                           serde = '1'\n[features]\nextra = []\n";

    /// What `read` finds in a project with the manifest `text` in `app`.
    pub(super) fn of_app<T>(text: &str, read: impl FnOnce(&ModulePlacementInput<'_>) -> T) -> T {
        let path = ProjectPath::new("app/Cargo.toml").expect("manifest path");
        let key = crate::test_capture::static_key(text);
        let sources = [PackageSource::new(&path, text).with_identity(&key)];
        let language = rift_syntax::ShippedLanguage::Rust.language();
        let input = ModulePlacementInput::project(
            &rift_protocol::identity::SymbolNamespace::Local,
            &language,
            &[],
            &sources,
            &[],
            crate::ExactPackageLimits::new(10, 65_536),
        )
        .expect("captured manifest");
        read(&input)
    }

    pub(super) fn manifests(
        text: &str,
        previous: Option<&Arc<CargoManifests>>,
    ) -> Arc<CargoManifests> {
        of_app(text, |input| CargoManifests::updated(previous, input))
    }

    #[test]
    fn a_manifest_read_again_under_its_identity_is_the_held_one() {
        let first = manifests(WRITTEN, None);
        assert!(Arc::ptr_eq(&first, &manifests(WRITTEN, Some(&first))));
    }

    #[test]
    fn a_syntax_error_is_logged_with_its_line_once_per_reading() {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("recorder");
        let held = manifests(&WRITTEN.replace("'0.1.0'", ""), None);
        assert_eq!(held.at("app").expect("app").error_line, Some(3));
        manifests(&WRITTEN.replace("'0.1.0'", ""), Some(&held));
        manifests(WRITTEN, None);
        drop(recorder);
        let lines = drain
            .queued_records()
            .iter()
            .filter(|record| record.message() == "Read a Cargo manifest with a syntax error")
            .map(|record| serde_json::from_str::<serde_json::Value>(record.fields()))
            .map(|fields| fields.expect("record fields")["line"].clone())
            .collect::<Vec<_>>();
        assert_eq!(lines, ["3"]);
    }

    #[test]
    fn manifests_differ_only_in_what_a_reader_takes_from_them() {
        let first = manifests(WRITTEN, None);
        for (from, to) in [
            ("[features]", "# A comment.\n[features]"),
            (
                "version = '0.1.0'\nedition = '2021'",
                "edition = '2021'\nversion = '0.2.0'",
            ),
            (
                "serde = '1'",
                "serde = { version = '2', features = ['derive'] }",
            ),
            ("version = '1' }", "version = '3' }"),
        ] {
            let text = WRITTEN.replace(from, to);
            assert_ne!(text, WRITTEN);
            assert_eq!(first, manifests(&text, Some(&first)), "{text}");
        }
        for (from, to) in [
            ("extra = []", "extra = []\ndefault = ['extra']"),
            ("'2021'", "'2015'"),
            ("'../shapes'", "'../other'"),
            (
                "serde = '1'",
                "serde = { version = '1', package = 'other' }",
            ),
            ("serde = '1'", "serde = { version = '1', optional = true }"),
            ("[features]", "[[bin]]\nname = 'tool'\n[features]"),
            ("name = 'app'", "name = "),
        ] {
            let text = WRITTEN.replace(from, to);
            assert_ne!(text, WRITTEN);
            assert_ne!(first, manifests(&text, Some(&first)), "{text}");
        }
    }

    #[test]
    fn the_version_of_the_conditional_chain_crate_is_compared() {
        let depending = |entry: &str| {
            let text = WRITTEN.replace("serde = '1'", &format!("serde = '1'\n{entry}"));
            assert_ne!(text, WRITTEN);
            manifests(&text, None)
        };
        let first = depending("cfg-if = '1'");
        assert_eq!(first, depending("cfg-if = '1'"));
        for other in [
            "cfg-if = '0.1'",
            "cfg-if = { version = '1', features = ['core'] }",
        ] {
            assert_ne!(first, depending(other), "{other}");
        }
    }
}
