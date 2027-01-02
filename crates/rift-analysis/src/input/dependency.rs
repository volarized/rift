use rift_error::{RiftError, errors};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace, SymbolPath};
use rift_protocol::index::{PackagePublication, PackageSourceUnit, PackageSymbol};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_syntax::ShippedLanguage;
use serde::Deserialize;
use std::collections::BTreeMap;

use super::{ModulePlacementInput, PackageSource};

/// Rust imports can bind several namespaces. Calls and reads share the value
/// namespace, independently of any type written with the same path.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DependencyUse {
    Import,
    Type,
    Value,
}

impl DependencyUse {
    pub(crate) fn for_role(role: rift_core::ReferenceRole) -> Self {
        use rift_core::ReferenceRole;
        match role {
            ReferenceRole::Read | ReferenceRole::Call | ReferenceRole::Write => Self::Value,
            ReferenceRole::Type => Self::Type,
            _ => Self::Import,
        }
    }

    /// Only a declaration's final component can carry a namespace suffix.
    fn name(self, member: &str) -> Option<&str> {
        let Some((name, suffix)) = member.rsplit_once('@') else {
            return Some(member);
        };
        match suffix {
            "type" if self != Self::Value => Some(name),
            "value" | "variant" if self != Self::Type => Some(name),
            "field" | "macro" if self == Self::Import => Some(name),
            _ if self == Self::Import && suffix.starts_with("trait(") && suffix.ends_with(')') => {
                Some(name)
            }
            _ => None,
        }
    }

    pub(crate) fn source_path(self, identity: &SymbolAddress) -> Option<Vec<String>> {
        let path = identity.path();
        let mut parts = path.as_components().to_vec();
        if ShippedLanguage::of(&identity.language()) == Some(ShippedLanguage::Rust)
            && !path.declarations().is_empty()
        {
            let member = parts.last_mut()?;
            member.truncate(self.name(member)?.len());
        }
        Some(parts)
    }
}

/// An admitted dependency publication and its original selected sources.
///
/// The caller supplies a publication accepted from the selected immutable release.
/// Namespace input validates its manifest selector. Requested declarations retain
/// their defining owner; foreign objects are never copied into the source publication.
#[derive(Debug, Clone, Copy)]
pub struct PackageDependency<'input> {
    name: &'input str,
    manifest: PackageSource<'input>,
    publication: &'input PackagePublication,
    sources: &'input [PackageSource<'input>],
}

impl<'input> PackageDependency<'input> {
    /// Borrows one dependency witness; `with_dependencies` validates its selector.
    #[must_use]
    pub const fn new(
        name: &'input str,
        manifest: PackageSource<'input>,
        publication: &'input PackagePublication,
        sources: &'input [PackageSource<'input>],
    ) -> Self {
        Self {
            name,
            manifest,
            publication,
            sources,
        }
    }

    /// Authored dependency name from the source package's manifest.
    #[must_use]
    pub const fn name(self) -> &'input str {
        self.name
    }

    pub(crate) const fn manifest_path(self) -> &'input rift_core::ProjectPath {
        self.manifest.path()
    }

    /// Cargo exposes the selected library under its own name unless the
    /// consumer renamed the dependency in its manifest.
    pub(crate) fn crate_binding(self) -> Option<String> {
        let SymbolNamespace::Package { name, .. } = &self.publication.namespace else {
            return None;
        };
        if self.name == name {
            self.publication.library.clone()
        } else {
            Some(self.name.replace('-', "_"))
        }
    }

    /// Original selected dependency source bytes.
    #[must_use]
    pub const fn sources(self) -> &'input [PackageSource<'input>] {
        self.sources
    }

    /// Admitted defining publication, borrowed without retaining its graph.
    #[must_use]
    pub const fn publication(self) -> &'input PackagePublication {
        self.publication
    }

    /// Selects supported exact Cargo and npm dependencies from the original package manifest.
    ///
    /// The result identifies requested releases, not admitted declarations. Non-exact,
    /// alternate-registry, path, Git, and workspace selectors remain unresolved.
    ///
    /// # Errors
    /// Returns the existing input refusal for changed owner metadata or exceeded bounds.
    pub fn selectors(
        release: &Revision,
        manifest: PackageSource<'_>,
        limits: super::ExactPackageLimits,
    ) -> Result<Vec<(String, Revision)>, RiftError> {
        if manifest.text().len() > limits.syntax().source_bytes_max()
            || u64::try_from(manifest.text().len()).map_err(|_| invalid())? > limits.bytes_max()
        {
            return Err(invalid());
        }
        let RevisionPoint::Release(SymbolNamespace::Package { manager, name, .. }, version) =
            release.point()
        else {
            return Err(invalid());
        };
        let file = manifest.path().as_str().rsplit('/').next();
        if manager == "npm" && file == Some("package.json") {
            let metadata = NpmDependencies::read(manifest.text(), name, version)?;
            if metadata.dependencies.len()
                > usize::try_from(limits.files_max()).map_err(|_| invalid())?
            {
                return Err(invalid());
            }
            return Ok(metadata
                .dependencies
                .keys()
                .filter_map(|name| {
                    metadata
                        .release(name)
                        .map(|release| (name.clone(), release))
                })
                .collect());
        }
        if manager != "cargo" || file != Some("Cargo.toml") {
            return Err(invalid());
        }
        let metadata = CargoDependencies::read(manifest.text())?;
        if metadata.package.name != *name
            || metadata.package.version != *version
            || metadata.dependencies.len()
                > usize::try_from(limits.files_max()).map_err(|_| invalid())?
        {
            return Err(invalid());
        }
        Ok(metadata
            .dependencies
            .into_iter()
            .filter_map(|(name, selector)| selector.release(&name).map(|release| (name, release)))
            .collect())
    }

    pub(super) fn validate(self, input: &ModulePlacementInput<'_>) -> Result<(), RiftError> {
        let admitted = input
            .files()
            .iter()
            .chain(input.context_sources())
            .find(|source| source.path() == self.manifest.path())
            .ok_or_else(invalid)?;
        if self.manifest.text().len() > input.syntax().source_bytes_max()
            || self.manifest.text() != admitted.text()
            || self.manifest.source_unit() != admitted.source_unit()
            || self.manifest.origin() != admitted.origin()
            || self.publication.analyzer_revision != crate::analyzer_revision()
        {
            return Err(invalid());
        }
        let SymbolNamespace::Package { manager, name, .. } = input.namespace() else {
            return Err(invalid());
        };
        let language = ShippedLanguage::of(input.language()).ok_or_else(invalid)?;
        let file = self.manifest.path().as_str().rsplit('/').next();
        if manager == "npm" && language.is_ecmascript() && file == Some("package.json") {
            let metadata = NpmDependencies::read(
                self.manifest.text(),
                name,
                input.release_version().ok_or_else(invalid)?,
            )?;
            let release = metadata.release(self.name).ok_or_else(invalid)?;
            if release != self.publication.revision
                || !release.answers_for(&self.publication.namespace)
            {
                return Err(invalid());
            }
            return Ok(());
        }
        if language != ShippedLanguage::Rust
            || input.language().dialect.is_some()
            || file != Some("Cargo.toml")
        {
            return Err(invalid());
        }
        let metadata = CargoDependencies::read(self.manifest.text())?;
        if manager != "cargo"
            || metadata.package.name != *name
            || input.release_version() != Some(metadata.package.version.as_str())
        {
            return Err(invalid());
        }
        let selector = metadata.dependencies.get(self.name).ok_or_else(invalid)?;
        if !self
            .publication
            .revision
            .answers_for(&self.publication.namespace)
            || self
                .publication
                .namespace
                .registry()
                .is_none_or(|registry| registry.as_str() != "crates.io")
            || !selector.matches(self.name, &self.publication.revision)
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(crate) fn target(
        self,
        path: &[String],
        language: &rift_protocol::read::Language,
        usage: DependencyUse,
        work: &mut usize,
    ) -> Option<(
        rift_protocol::identity::SymbolAddress,
        &'input PackageSymbol,
        &'input PackageSourceUnit,
    )> {
        let (head, tail) = path.split_first()?;
        if ShippedLanguage::of(language)?.is_ecmascript() {
            let module = self.name.split('/').map(str::to_owned).collect::<Vec<_>>();
            let declarations = path.strip_prefix(module.as_slice())?;
            let requested = SymbolPath::declaration(module, declarations.to_vec());
            let row = (*self.npm_exports(work).get(&requested)?)?;
            let (declaration, unit) = self.declaration(&row.symbol, work)?;
            return Some((row.symbol.clone(), declaration, unit));
        }
        if *head != self.crate_binding()? {
            return None;
        }
        self.export(tail, language, usage, work)
    }

    /// Index a publication once, keeping the module boundary and the language of
    /// the actual declaration. Two declarations at one path cannot prove a pin.
    pub(crate) fn npm_exports(
        self,
        work: &mut usize,
    ) -> BTreeMap<SymbolPath, Option<&'input PackageSymbol>> {
        let sources = unique_keys(self.sources, |source| source.path().as_str());
        let units = unique_keys(&self.publication.units, |unit| &unit.unit);
        let declarations = unique_keys(&self.publication.declarations, |row| &row.symbol);
        let mut verified = BTreeMap::new();
        let mut exports = BTreeMap::new();
        for object in &self.publication.objects {
            charge(work, 1);
            let Some(identity) = object.fqdn.as_ref() else {
                continue;
            };
            let path = identity.path();
            let entry = exports.entry(path.clone());
            let checked = || {
                let row = (*declarations.get(identity)?)?;
                let unit = (*units.get(&row.unit)?)?;
                let source = (*sources.get(unit.path.0.as_str())?)?;
                if !crate::analyzer::object_has_owner(object, &self.publication.namespace)
                    || !ShippedLanguage::of(&object.language)?.is_ecmascript()
                    || object.language != identity.language()
                    || object.language != unit.language
                    || path.declarations().last() != Some(&object.name)
                    || !row.public
                    || !row.source_complete
                    || !unit.source_complete
                {
                    return None;
                }
                (*verified
                    .entry(&unit.unit)
                    .or_insert_with(|| self.check_unit(unit, source, work)))?;
                check_text(row, unit, work)?;
                Some(row)
            };
            entry.and_modify(|row| *row = None).or_insert_with(checked);
        }
        exports
    }

    /// Compare the full path under the published Cargo library.
    /// The caller has already selected the package that owns the import.
    pub(crate) fn export(
        self,
        tail: &[String],
        language: &rift_protocol::read::Language,
        usage: DependencyUse,
        work: &mut usize,
    ) -> Option<(
        SymbolAddress,
        &'input PackageSymbol,
        &'input PackageSourceUnit,
    )> {
        let root = match &self.publication.namespace {
            SymbolNamespace::Package { manager, .. }
                if manager == "cargo"
                    && ShippedLanguage::of(language)? == ShippedLanguage::Rust =>
            {
                self.publication.library.as_deref()?
            }
            _ => return None,
        };
        let mut requested = vec![root.to_owned()];
        requested.extend_from_slice(tail);
        let mut found = None;
        for object in &self.publication.objects {
            charge(work, 1);
            let Some(identity) = object.fqdn.as_ref() else {
                continue;
            };
            charge(work, identity.as_str().len());
            if crate::analyzer::object_has_owner(object, &self.publication.namespace)
                && identity.language() == *language
                && usage.source_path(identity).as_deref() == Some(requested.as_slice())
                && found.replace(identity).is_some()
            {
                return None;
            }
        }
        let wire = found?;
        let (declaration, unit) = self.declaration(wire, work)?;
        Some((wire.clone(), declaration, unit))
    }

    /// Follows `aliases` edges of the admitted publication from `identity` to the identity
    /// that declares it. Of several `aliases` edges from one identity, the walk takes one
    /// Rift's own analysis wrote over one a producer wrote, then static analysis over an
    /// engine or a language server, then the first in the publication's edge order. A
    /// cycle or an exceeded bound answers the last identity reached.
    ///
    /// The publication keeps its edges in [`StoredEdge::stored_order`], so the edges from
    /// one identity form one run that a binary search finds.
    ///
    /// [`StoredEdge::stored_order`]: rift_protocol::index::StoredEdge::stored_order
    pub(crate) fn defining(
        self,
        mut identity: rift_protocol::identity::SymbolAddress,
        work: &mut usize,
    ) -> rift_protocol::identity::SymbolAddress {
        let rank = |edge: &rift_protocol::index::StoredEdge| {
            (
                edge.producer.is_some(),
                edge.provider != rift_protocol::read::EdgeProvider::Static,
            )
        };
        let edges = &self.publication.edges;
        let mut visited = std::collections::BTreeSet::new();
        while visited.insert(identity.clone()) {
            let start = edges.partition_point(|edge| edge.from.as_str() < identity.as_str());
            let mut next = None;
            for edge in edges[start..]
                .iter()
                .take_while(|edge| edge.from.as_str() == identity.as_str())
            {
                charge(work, 1);
                if edge.kinds.contains(&rift_protocol::read::EdgeKind::Aliases)
                    && next.is_none_or(|chosen| rank(edge) < rank(chosen))
                {
                    next = Some(edge);
                }
            }
            match next.map(|edge| edge.to.clone()) {
                Some(next) => identity = next,
                None => break,
            }
        }
        identity
    }

    /// Checks one requested target against admitted identity and original source.
    ///
    /// Every visited row and compared source byte spends the caller's work bound.
    /// Missing, duplicate, private, truncated, or changed witnesses return `None`.
    pub(crate) fn declaration(
        self,
        identity: &SymbolAddress,
        work: &mut usize,
    ) -> Option<(&'input PackageSymbol, &'input PackageSourceUnit)> {
        let parsed = SymbolAddress::parse(identity.as_str()).ok()?;
        let SymbolNamespace::Package { manager, .. } = &self.publication.namespace else {
            return None;
        };
        let language = ShippedLanguage::of(&parsed.language())?;
        if language.package_manager()? != manager
            || !(language == ShippedLanguage::Rust || language.is_ecmascript())
        {
            return None;
        }
        let object = unique(self.publication.objects.iter(), work, |object| {
            object.fqdn.as_ref() == Some(identity)
        })?;
        if object.language != parsed.language()
            || DependencyUse::Import.source_path(&parsed)?.last() != Some(&object.name)
        {
            return None;
        }
        let declaration = unique(self.publication.declarations.iter(), work, |row| {
            &row.symbol == identity
        })?;
        if !declaration.public || !declaration.source_complete {
            return None;
        }
        let unit = unique(self.publication.units.iter(), work, |unit| {
            unit.unit == declaration.unit
        })?;
        if !unit.source_complete || unit.language != parsed.language() {
            return None;
        }
        let source = unique(self.sources.iter(), work, |source| {
            source.path().as_str() == unit.path.0.as_str()
        })?;
        self.check_unit(unit, source, work)?;
        check_text(declaration, unit, work)?;
        Some((declaration, unit))
    }

    fn check_unit(
        self,
        unit: &PackageSourceUnit,
        source: &PackageSource<'_>,
        work: &mut usize,
    ) -> Option<()> {
        let physical = source.source_unit()?;
        if physical.source_owner() != Some(&self.publication.namespace.address_namespace())
            || source
                .origin()
                .and_then(super::observed_origin)
                .is_none_or(|(owner, version)| {
                    owner != self.publication.namespace
                        || self.publication.revision.release_version() != Some(version)
                })
            || physical.to_string() != unit.unit.as_str()
        {
            return None;
        }
        charge(work, unit.source.len());
        if unit.source != source.text() {
            return None;
        }
        Some(())
    }
}

fn unique_keys<'a, K: Ord, T>(
    rows: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> BTreeMap<K, Option<&'a T>> {
    let mut index = BTreeMap::new();
    for row in rows {
        index
            .entry(key(row))
            .and_modify(|held| *held = None)
            .or_insert(Some(row));
    }
    index
}

fn check_text(
    declaration: &PackageSymbol,
    unit: &PackageSourceUnit,
    work: &mut usize,
) -> Option<()> {
    let start = usize::try_from(declaration.range.start).ok()?;
    let end = usize::try_from(declaration.range.end).ok()?;
    let original = unit.source.get(start..end)?;
    charge(work, original.len());
    if original != declaration.source {
        return None;
    }
    Some(())
}

/// Only an exact version of a registry package identifies a release.
#[derive(Deserialize)]
struct NpmDependencies {
    name: String,
    version: String,
    #[serde(default)]
    dependencies: BTreeMap<String, String>,
    #[serde(flatten)]
    other: BTreeMap<String, serde_json::Value>,
}

impl NpmDependencies {
    fn read(text: &str, name: &str, version: &str) -> Result<Self, RiftError> {
        let metadata: Self = serde_json::from_str(text).map_err(|_| invalid())?;
        if metadata.name != name || metadata.version != version {
            return Err(invalid());
        }
        Ok(metadata)
    }

    fn release(&self, name: &str) -> Option<Revision> {
        let version = self.dependencies.get(name)?;
        for section in [
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ] {
            if let Some(other) = self.other.get(section).and_then(|table| table.get(name))
                && other.as_str() != Some(version.as_str())
            {
                return None;
            }
        }
        semver::Version::parse(version).ok()?;
        let registry = SymbolNamespace::default_registry("npm")?;
        let owner = SymbolNamespace::registry_package("npm", registry, name).ok()?;
        Revision::release(&owner, version).ok()
    }
}

fn invalid() -> RiftError {
    errors::analysis::package_input_identity_invalid().error()
}

fn charge(work: &mut usize, amount: usize) {
    *work = work.saturating_add(amount);
}

fn unique<'input, T>(
    rows: impl Iterator<Item = &'input T>,
    work: &mut usize,
    matches: impl Fn(&T) -> bool,
) -> Option<&'input T> {
    let mut selected = None;
    for row in rows {
        charge(work, 1);
        if matches(row) && selected.replace(row).is_some() {
            return None;
        }
    }
    selected
}

#[derive(Deserialize)]
struct CargoDependencies {
    package: CargoPackage,
    #[serde(default)]
    dependencies: BTreeMap<String, CargoDependency>,
}

impl CargoDependencies {
    fn read(text: &str) -> Result<Self, RiftError> {
        let table = toml::from_str::<toml::Table>(text).map_err(|_| invalid())?;
        let patches = crate::static_resolution::patched_crates(&table);
        let mut metadata: Self = toml::Value::Table(table)
            .try_into()
            .map_err(|_| invalid())?;
        metadata.dependencies.retain(|name, selector| {
            let selected = match selector {
                CargoDependency::Version(_) => None,
                CargoDependency::Selected(entry) => entry.package.as_ref(),
            };
            !patches.contains(selected.unwrap_or(name))
        });
        Ok(metadata)
    }
}

#[derive(Deserialize)]
struct CargoPackage {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CargoDependency {
    Version(String),
    Selected(CargoSelection),
}

#[derive(Deserialize)]
struct CargoSelection {
    version: Option<String>,
    package: Option<String>,
    registry: Option<String>,
    #[serde(rename = "registry-index")]
    registry_index: Option<String>,
    path: Option<String>,
    git: Option<String>,
    workspace: Option<bool>,
}

impl CargoDependency {
    fn release(&self, binding: &str) -> Option<Revision> {
        let (name, version) = match self {
            Self::Version(version) => (binding, version.as_str()),
            Self::Selected(selected) => {
                if selected.registry.is_some()
                    || selected.registry_index.is_some()
                    || selected.path.is_some()
                    || selected.git.is_some()
                    || selected.workspace.is_some()
                {
                    return None;
                }
                (
                    selected.package.as_deref().unwrap_or(binding),
                    selected.version.as_deref()?,
                )
            }
        };
        let version = version.strip_prefix('=')?;
        let release = rift_protocol::read::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
        }
        .release()
        .ok()?;
        self.matches(binding, &release).then_some(release)
    }

    fn matches(&self, binding: &str, release: &Revision) -> bool {
        let RevisionPoint::Release(SymbolNamespace::Package { manager, name, .. }, version) =
            release.point()
        else {
            return false;
        };
        if manager != "cargo" {
            return false;
        }
        let expected = format!("={version}");
        match self {
            Self::Version(selected) => binding == name && selected == &expected,
            Self::Selected(selected) => {
                selected.package.as_deref().unwrap_or(binding) == name
                    && selected.version.as_deref() == Some(expected.as_str())
                    && selected.registry.is_none()
                    && selected.registry_index.is_none()
                    && selected.path.is_none()
                    && selected.git.is_none()
                    && selected.workspace.is_none()
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{ExactPackageInput, ExactPackageLimits, PackageAnalyzer};
    use rift_core::{ContributionOrigin, SourceKind, SourceLocation, SourceUnitId};
    use rift_protocol::read::{Language, PackageIdentity};

    const TARGET: &str = "pub trait Serialize {}";

    pub(crate) fn fixture(check: impl FnOnce(PackageDependency<'_>, ModulePlacementInput<'_>)) {
        fixture_with_library("serde_core", check);
    }

    fn fixture_with_library(
        library: &str,
        check: impl FnOnce(PackageDependency<'_>, ModulePlacementInput<'_>),
    ) {
        let package = PackageIdentity {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "serde_core".to_owned(),
            version: "1.0.228".to_owned(),
        };
        let owner = package.namespace().expect("target owner");
        let origin = ContributionOrigin::new(
            Some(SourceLocation::Dependency {
                package: package.clone(),
            }),
            SourceKind::Authored,
        )
        .expect("target origin");
        let language = Language::from_identity_segment("rust").expect("Rust");
        let root = rift_core::ProjectPath::new("src/lib.rs").expect("root");
        let manifest_path = rift_core::ProjectPath::new("Cargo.toml").expect("manifest");
        let unit = SourceUnitId::for_owner(owner.clone(), root.as_str()).expect("unit");
        let sources = [PackageSource::new(&root, TARGET)
            .with_source_unit(&unit, &origin)
            .expect("source")];
        let cargo = format!(
            "[package]\nname='serde_core'\nversion='1.0.228'\n[lib]\nname='{library}'\npath='src/lib.rs'\n"
        );
        let metadata = [PackageSource::new(&manifest_path, &cargo)];
        let limits = ExactPackageLimits::new(4, 1_048_576);
        let target = ExactPackageInput::new(&owner, &language, &origin, &sources, limits)
            .expect("target input")
            .with_framework_context(&metadata, &[])
            .expect("metadata")
            .with_library(&owner, metadata[0], sources[0])
            .expect("library");
        let analysis = PackageAnalyzer::analyze(target, 1).expect("target analysis");
        let source_package = PackageIdentity {
            name: "serde".to_owned(),
            ..package
        };
        let source_owner = source_package.namespace().expect("source owner");
        let source_origin = ContributionOrigin::new(
            Some(SourceLocation::Dependency {
                package: source_package,
            }),
            SourceKind::Authored,
        )
        .expect("source origin");
        let source_files = [PackageSource::new(&root, "pub use serde_core::Serialize;")];
        let source_metadata = [PackageSource::new(
            &manifest_path,
            "[package]\nname='serde'\nversion='1.0.228'\n[dependencies.serde_core]\nversion='=1.0.228'\n",
        )];
        let source = ExactPackageInput::new(
            &source_owner,
            &language,
            &source_origin,
            &source_files,
            limits,
        )
        .expect("source input")
        .with_framework_context(&source_metadata, &[])
        .expect("source metadata");
        check(
            PackageDependency::new(
                "serde_core",
                source_metadata[0],
                analysis.publication(),
                &sources,
            ),
            source.module_placement_input(),
        );
    }

    fn release(input: &ModulePlacementInput<'_>) -> Revision {
        let version = input
            .release_version()
            .expect("package input names its release");
        Revision::release(input.namespace(), version).expect("release revision")
    }

    fn identity(dependency: PackageDependency<'_>) -> &SymbolAddress {
        &dependency
            .publication
            .declarations
            .iter()
            .find(|row| row.symbol.as_str().ends_with("#Serialize"))
            .expect("observed trait")
            .symbol
    }

    fn declaration_index(publication: &PackagePublication, target: &SymbolAddress) -> usize {
        publication
            .declarations
            .iter()
            .position(|row| &row.symbol == target)
            .expect("observed declaration")
    }

    #[test]
    fn renamed_dependency_uses_the_library_target_and_exact_module() {
        fixture_with_library("engine", |dependency, _| {
            let renamed = PackageDependency {
                name: "wrapper",
                ..dependency
            };
            let language = identity(dependency).language();
            let (selected, _, _) = renamed
                .target(
                    &["wrapper".into(), "Serialize".into()],
                    &language,
                    DependencyUse::Import,
                    &mut 0,
                )
                .expect("library export");
            assert!(selected.as_str().ends_with("/engine#Serialize"));
            assert!(
                renamed
                    .target(
                        &["wrapper".into(), "inner".into(), "Serialize".into()],
                        &language,
                        DependencyUse::Import,
                        &mut 0
                    )
                    .is_none()
            );
        });
    }

    fn npm_call_targets(
        language: ShippedLanguage,
        consumer: &str,
    ) -> (Revision, Vec<(String, Option<Revision>)>) {
        let package = |name: &str| PackageIdentity {
            manager: "npm".to_owned(),
            registry: SymbolNamespace::default_registry("npm")
                .expect("registry")
                .into(),
            name: name.into(),
            version: "1.0.0".into(),
        };
        let authored = |package| {
            ContributionOrigin::new(
                Some(SourceLocation::Dependency { package }),
                SourceKind::Authored,
            )
            .expect("package origin")
        };
        let path = |name: &str| rift_core::ProjectPath::new(name).expect("path");
        let owner = package("beacon").namespace().expect("owner");
        let origin = authored(package("beacon"));
        let manifest = path("package.json");
        let (entry, other, metadata) = if language.is_typescript() {
            (
                path("index.ts"),
                path("bag.ts"),
                r#"{"name":"beacon","version":"1.0.0","main":"index.ts"}"#,
            )
        } else {
            (
                path("index.js"),
                path("bag.js"),
                r#"{"name":"beacon","version":"1.0.0","type":"module","exports":{".":"./index.js","./bag":"./bag.js"}}"#,
            )
        };
        let metadata = [PackageSource::new(&manifest, metadata)];
        let first = SourceUnitId::for_owner(owner.clone(), entry.as_str()).expect("entry");
        let second = SourceUnitId::for_owner(owner.clone(), other.as_str()).expect("subpath");
        let files = [
            PackageSource::new(
                &entry,
                "export function load() {} export const bag = new Map();",
            )
            .with_source_unit(&first, &origin)
            .expect("entry"),
            PackageSource::new(&other, "export function get() {}")
                .with_source_unit(&second, &origin)
                .expect("subpath"),
        ];
        let limits = ExactPackageLimits::new(8, 65_536);
        let language = language.language();
        let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)
            .expect("target")
            .with_framework_context(&metadata, &[])
            .expect("exports");
        let target = PackageAnalyzer::analyze(input, 1).expect("published dependency");
        let publication = target.publication();
        let metadata = [PackageSource::new(
            &manifest,
            r#"{"name":"reader","version":"1.0.0","type":"module","main":"index.js","dependencies":{"beacon":"1.0.0","newer":"npm:beacon@2.0.0"}}"#,
        )];
        let dependencies = [PackageDependency::new(
            "beacon",
            metadata[0],
            publication,
            &files,
        )];
        let owner = package("reader").namespace().expect("reader");
        let origin = authored(package("reader"));
        let entry = path("index.js");
        let language = ShippedLanguage::JavaScript.language();
        let files = [PackageSource::new(&entry, consumer)];
        let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)
            .expect("consumer")
            .with_framework_context(&metadata, &[])
            .expect("manifest")
            .with_dependencies(&dependencies)
            .expect("admitted dependency");
        let analysis = PackageAnalyzer::analyze(input, 1).expect("consumer publication");
        let calls = analysis
            .publication()
            .edges
            .iter()
            .filter(|edge| edge.kinds.contains(&rift_protocol::read::EdgeKind::Calls))
            .map(|edge| (edge.to.as_str().to_owned(), edge.target_revision.clone()))
            .collect();
        (publication.revision.clone(), calls)
    }

    #[test]
    fn npm_alias_for_another_release_does_not_borrow_the_pin() {
        let (_, calls) = npm_call_targets(
            ShippedLanguage::JavaScript,
            "import { load } from 'newer'; export function run() { load(); }",
        );
        assert_eq!(
            calls,
            [("rift://symbol/javascript/beacon#load".to_owned(), None)]
        );
    }

    #[test]
    fn npm_member_and_subpath_keep_distinct_pins() {
        let (_, calls) = npm_call_targets(
            ShippedLanguage::JavaScript,
            "import { bag } from 'beacon'; export function run() { bag.get('k'); }",
        );
        assert_eq!(
            calls,
            [("rift://symbol/javascript/beacon#bag/get".to_owned(), None)]
        );
        let (release, calls) = npm_call_targets(
            ShippedLanguage::JavaScript,
            "import { get } from 'beacon/bag'; export function run() { get(); }",
        );
        assert_eq!(
            calls,
            [(
                "rift://symbol/javascript/beacon/bag#get".to_owned(),
                Some(release)
            )]
        );
    }

    #[test]
    fn npm_pin_uses_the_admitted_typescript_declaration() {
        let (release, calls) = npm_call_targets(
            ShippedLanguage::TypeScript,
            "import { load } from 'beacon'; export function run() { load(); }",
        );
        assert_eq!(
            calls,
            [(
                "rift://symbol/typescript/beacon#load".to_owned(),
                Some(release)
            )]
        );
    }

    #[test]
    fn npm_entry_alias_and_definition_keep_their_own_modules() {
        let package = |name: &str| PackageIdentity {
            manager: "npm".to_owned(),
            registry: SymbolNamespace::default_registry("npm")
                .expect("registry")
                .into(),
            name: name.into(),
            version: "1.0.0".into(),
        };
        let authored = |package| {
            ContributionOrigin::new(
                Some(SourceLocation::Dependency { package }),
                SourceKind::Authored,
            )
            .expect("package origin")
        };
        let language = ShippedLanguage::JavaScript.language();
        let path = |name: &str| rift_core::ProjectPath::new(name).expect("path");
        let (entry, inner, manifest) =
            (path("index.js"), path("lib/inner.js"), path("package.json"));
        let owner = package("beacon").namespace().expect("owner");
        let origin = authored(package("beacon"));
        let unit = |path: &rift_core::ProjectPath| {
            SourceUnitId::for_owner(owner.clone(), path.as_str()).expect("unit")
        };
        let (entry_unit, inner_unit) = (unit(&entry), unit(&inner));
        let files = [
            PackageSource::new(&entry, "export { load } from './lib/inner.js';")
                .with_source_unit(&entry_unit, &origin)
                .expect("entry"),
            PackageSource::new(&inner, "export function load() {}")
                .with_source_unit(&inner_unit, &origin)
                .expect("inner"),
        ];
        let metadata = [PackageSource::new(
            &manifest,
            r#"{"name":"beacon","version":"1.0.0","type":"module","exports":"./index.js"}"#,
        )];
        let limits = ExactPackageLimits::new(8, 65_536);
        let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)
            .expect("target")
            .with_framework_context(&metadata, &[])
            .expect("exports");
        let target = PackageAnalyzer::analyze(input, 1).expect("published dependency");
        let metadata = [PackageSource::new(
            &manifest,
            r#"{"name":"reader","version":"1.0.0","type":"module","main":"index.js","dependencies":{"beacon":"1.0.0"}}"#,
        )];
        let publication = target.publication();
        let dependency = PackageDependency::new("beacon", metadata[0], publication, &files);
        let find = |name: &str| {
            dependency.target(
                &[name.into(), "load".into()],
                &language,
                DependencyUse::Value,
                &mut 0,
            )
        };
        let (alias, _, source) = find("beacon").expect("entry alias");
        assert_eq!(alias.as_str(), "rift://symbol/javascript/beacon#load");
        assert_eq!(source.path.0, "index.js");
        assert!(find("other").is_none());
        let defined = dependency.defining(alias, &mut 0);
        assert_eq!(
            defined.as_str(),
            "rift://symbol/javascript/beacon/lib/inner.js#load"
        );

        let reader = package("reader");
        let owner = reader.namespace().expect("reader");
        let selected = PackageDependency::selectors(
            &Revision::release(&owner, &reader.version).expect("reader revision"),
            metadata[0],
            limits,
        )
        .expect("selected dependency");
        assert_eq!(
            selected,
            [("beacon".to_owned(), publication.revision.clone())]
        );
        let origin = authored(reader);
        let files = [PackageSource::new(
            &entry,
            "import { load } from 'beacon'; export function run() { load(); }",
        )];
        let dependencies = [dependency];
        let input = ExactPackageInput::new(&owner, &language, &origin, &files, limits)
            .expect("consumer")
            .with_framework_context(&metadata, &[])
            .expect("manifest")
            .with_dependencies(&dependencies)
            .expect("admitted dependency");
        let analysis = PackageAnalyzer::analyze(input, 1).expect("consumer publication");
        let calls = analysis
            .publication()
            .edges
            .iter()
            .filter(|edge| edge.kinds.contains(&rift_protocol::read::EdgeKind::Calls))
            .map(|edge| (&edge.to, edge.target_revision.as_ref()))
            .collect::<Vec<_>>();
        assert_eq!(calls, [(&defined, Some(&publication.revision))]);
    }

    #[test]
    fn dependency_target_keeps_the_entry_module_when_names_collide() {
        fixture(|dependency, _| {
            let target = identity(dependency);
            let mut publication = dependency.publication.clone();
            let mut internal = publication
                .objects
                .iter()
                .find(|object| object.fqdn.as_ref() == Some(target))
                .expect("trait")
                .clone();
            internal.fqdn =
                Some(SymbolAddress::parse("rift://symbol/rust/inner#Serialize").expect("internal"));
            publication.objects.insert(0, internal);
            for name in ["serde_core", "renamed"] {
                let changed = PackageDependency {
                    name,
                    publication: &publication,
                    ..dependency
                };
                let (selected, _, _) = changed
                    .target(
                        &[name.to_owned(), "Serialize".to_owned()],
                        &target.language(),
                        DependencyUse::Import,
                        &mut 0,
                    )
                    .expect("entry");
                assert_eq!(&selected, target);
            }
        });
    }

    #[test]
    fn dependency_witness_keeps_defining_owner_and_original_declaration() {
        fixture(|dependency, input| {
            dependency.validate(&input).expect("exact selector");
            let mut work = 0;
            let (declaration, unit) = dependency
                .declaration(identity(dependency), &mut work)
                .expect("admitted target");
            assert!(std::ptr::eq(
                declaration,
                &raw const dependency.publication.declarations
                    [declaration_index(dependency.publication, identity(dependency))]
            ));
            assert_eq!(declaration.source, TARGET);
            assert_eq!(unit.source, TARGET);
            assert_eq!(
                rift_core::SourceUnitId::parse(unit.unit.as_str())
                    .expect("source unit")
                    .source_owner()
                    .expect("owner")
                    .clone(),
                dependency.publication.namespace.address_namespace()
            );
            assert!(work > 0);
        });
    }

    #[test]
    fn dependency_witness_refuses_wrong_selector_owner_and_manifest() {
        fixture(|dependency, input| {
            for version in ["1.0.227", "1.0.229"] {
                let mut publication = dependency.publication.clone();
                publication.revision =
                    Revision::release(&publication.namespace, version).expect("other release");
                assert!(
                    PackageDependency {
                        publication: &publication,
                        ..dependency
                    }
                    .validate(&input)
                    .is_err()
                );
            }
            assert!(
                PackageDependency {
                    name: "other",
                    ..dependency
                }
                .validate(&input)
                .is_err()
            );
            let path = rift_core::ProjectPath::new("other/Cargo.toml").expect("other manifest");
            let manifest = PackageSource::new(&path, dependency.manifest.text());
            assert!(
                PackageDependency {
                    manifest,
                    ..dependency
                }
                .validate(&input)
                .is_err()
            );
        });
    }

    #[test]
    fn dependency_witness_refuses_missing_and_ambiguous_targets() {
        fixture(|dependency, _| {
            let target = identity(dependency).clone();
            for duplicate in [false, true] {
                let mut publication = dependency.publication.clone();
                if duplicate {
                    publication.declarations.push(
                        publication.declarations[declaration_index(&publication, &target)].clone(),
                    );
                } else {
                    publication.declarations.clear();
                }
                let changed = PackageDependency {
                    publication: &publication,
                    ..dependency
                };
                assert!(changed.declaration(&target, &mut 0).is_none());
            }
            let missing = PackageDependency {
                sources: &[],
                ..dependency
            };
            assert!(missing.declaration(&target, &mut 0).is_none());
        });
    }

    #[test]
    fn dependency_witness_refuses_changed_range_bytes_and_truncated_source() {
        fixture(|dependency, _| {
            let target = identity(dependency).clone();
            for change in 0..4 {
                let mut publication = dependency.publication.clone();
                let index = declaration_index(&publication, &target);
                match change {
                    0 => publication.declarations[index].range.end += 1,
                    1 => publication.declarations[index].source.push(' '),
                    2 => publication.units[0].source_complete = false,
                    _ => publication.units[0].source.push(' '),
                }
                let changed = PackageDependency {
                    publication: &publication,
                    ..dependency
                };
                assert!(changed.declaration(&target, &mut 0).is_none());
            }
        });
    }

    #[test]
    fn dependency_witness_refuses_foreign_units_private_and_duplicate_objects() {
        fixture(|dependency, _| {
            let target = identity(dependency).clone();
            for change in 0..3 {
                let mut publication = dependency.publication.clone();
                let index = declaration_index(&publication, &target);
                match change {
                    0 => publication.declarations[index].public = false,
                    1 => {
                        let object = publication
                            .objects
                            .iter()
                            .find(|row| row.fqdn.as_ref() == Some(&target))
                            .expect("observed object");
                        publication.objects.push(object.clone());
                    }

                    _ => publication.units.push(publication.units[0].clone()),
                }
                let changed = PackageDependency {
                    publication: &publication,
                    ..dependency
                };
                assert!(changed.declaration(&target, &mut 0).is_none());
            }
            let foreign = SourceUnitId::for_owner(
                SymbolNamespace::Package {
                    manager: "cargo".to_owned(),
                    registry: "crates.io".to_owned(),
                    name: "other".to_owned(),
                },
                "src/lib.rs",
            )
            .expect("foreign unit");
            let package = rift_protocol::read::PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "other".to_owned(),
                version: "1.0.228".to_owned(),
            };
            let origin = ContributionOrigin::new(
                Some(SourceLocation::Dependency { package }),
                SourceKind::Authored,
            )
            .expect("foreign origin");
            let sources = [PackageSource::new(dependency.sources[0].path(), TARGET)
                .with_source_unit(&foreign, &origin)
                .expect("foreign source")];
            let changed = PackageDependency {
                sources: &sources,
                ..dependency
            };
            assert!(changed.declaration(&target, &mut 0).is_none());
        });
    }

    #[test]
    fn dependency_witness_charges_requested_lookup_before_returning_target() {
        fixture(|dependency, _| {
            let target = identity(dependency);
            let mut work = 0;
            assert!(dependency.declaration(target, &mut work).is_some());
            assert!(work > 0);
            let first = work;
            assert!(dependency.declaration(target, &mut work).is_some());
            assert_eq!(work, first * 2);
        });
    }
    #[test]
    fn dependency_selectors_keep_exact_renamed_owners_and_skip_unknown_versions() {
        fixture(|dependency, input| {
            let text = "[package]\nname='serde'\nversion='1.0.228'\n[dependencies]\nrenamed={package='serde_core',version='=1.0.228'}\nunknown='1.0'\nlocal={path='../local'}\nworkspace={workspace=true}\nforeign={version='=1.0.228',registry='other'}\n";
            let manifest = PackageSource::new(dependency.manifest.path(), text);
            let selected = PackageDependency::selectors(
                &release(&input),
                manifest,
                ExactPackageLimits::new(8, 1_048_576),
            )
            .expect("bounded original selectors");
            assert_eq!(
                selected,
                vec![(
                    "renamed".to_owned(),
                    dependency.publication.revision.clone()
                )]
            );
        });
    }

    #[test]
    fn dependency_selectors_refuse_changed_owner_and_count_or_byte_bounds() {
        fixture(|dependency, input| {
            let text = "[package]\nname='serde'\nversion='1.0.228'\n[dependencies]\nserde_core='=1.0.228'\nsecond='=1.0.228'\n";
            let manifest = PackageSource::new(dependency.manifest.path(), text);
            assert!(
                PackageDependency::selectors(
                    &release(&input),
                    manifest,
                    ExactPackageLimits::new(1, 1_048_576)
                )
                .is_err()
            );
            assert!(
                PackageDependency::selectors(
                    &release(&input),
                    manifest,
                    ExactPackageLimits::new(8, 1)
                )
                .is_err()
            );
            assert!(
                PackageDependency::selectors(
                    &dependency.publication.revision,
                    manifest,
                    ExactPackageLimits::new(8, 1_048_576)
                )
                .is_err()
            );
        });
    }

    #[test]
    fn dependency_witness_refuses_other_analyzer_revision() {
        fixture(|dependency, input| {
            let mut publication = dependency.publication.clone();
            publication.analyzer_revision =
                rift_protocol::read::DerivationRevision("other".to_owned());
            let changed = PackageDependency::new(
                dependency.name,
                dependency.manifest,
                &publication,
                dependency.sources,
            );
            assert!(changed.validate(&input).is_err());
        });
    }
}
