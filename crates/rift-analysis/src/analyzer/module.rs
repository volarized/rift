//! Logical Python placement from accepted import roots, preserving original source paths.

mod address;
pub(super) use address::symbol_address;

use rift_syntax::ShippedLanguage;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Included, Unbounded},
    sync::Arc,
};

use rift_protocol::identity::{SymbolAddress, SymbolNamespace, SymbolPath};
use rift_protocol::index::python_identifier_is_valid;
use rift_syntax::{PythonExtension, ScopedIdentityAnchors, SyntaxFacts, SyntaxSymbol};

use crate::{
    ExactPackageInput, FolderNames, ModulePlacementInput, PackageImportRoot,
    PackageImportRootOrigin, RequestedSources,
};

mod errors;
mod jvm;
pub(crate) mod python;
mod rust;
mod rust_cache;
pub(crate) mod typescript;

use self::errors::retain_valid_declarations;
pub(crate) use python::cache::PythonModuleCache;
pub(crate) use rust_cache::{
    CapturedModules, HeldModules, RustModuleCache, prepare_captured_context,
};
pub(crate) use typescript::cache::TypeScriptModuleCache;

/// One selected file with its retained, path-independent syntax facts.
pub(crate) struct SelectedFile<'source> {
    pub(crate) path: &'source rift_core::ProjectPath,
    pub(crate) source: &'source str,
    pub(crate) syntax: &'source SyntaxFacts,
    /// Identity key of the file `source` is.
    pub(crate) identity: rift_core::FileKey,
}

impl SelectedFile<'_> {
    /// The file's source under its identity key.
    pub(crate) const fn syntax_source(&self) -> rift_syntax::SyntaxSource<'_> {
        rift_syntax::SyntaxSource {
            path: self.path,
            text: self.source,
            identity: Some(&self.identity),
        }
    }
}

/// Original file paths and exact provider declaration names mapped to established IDs.
pub(super) type Anchors = BTreeMap<String, Arc<BTreeMap<String, SymbolAddress>>>;

#[cfg(test)]
mod captured_key_tests;
#[cfg(test)]
mod symbol_fqdns;

/// One export binding whose defining declaration and namespace are established.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExportBinding {
    pub(crate) path: String,
    pub(crate) binding: rift_syntax::SyntaxExportBinding,
    pub(crate) identity: SymbolAddress,
    pub(crate) target: SymbolAddress,
    pub(crate) target_owner: rift_protocol::identity::SymbolAddressNamespace,
    pub(crate) target_path: String,
    pub(crate) target_qualified_name: String,
    pub(crate) target_ordinal: usize,
    pub(crate) target_range: Option<rift_syntax::ByteRange>,
    pub(crate) name: String,
    pub(crate) qualified_name: String,
}

impl ExportBinding {
    /// Moves the positions this row holds in `path` through a body edit of that file: the
    /// binding when the row is exported from `path`, the target range when it targets
    /// `path`. `false` when a position lies inside the edit; the row is then left partly
    /// moved and must be dropped.
    pub(crate) fn shift(&mut self, path: &str, shift: rift_syntax::EditShift) -> bool {
        fn moved(range: &mut rift_syntax::ByteRange, shift: rift_syntax::EditShift) -> bool {
            match shift.map(*range) {
                rift_syntax::Mapped::Moved(next) => {
                    *range = next;
                    true
                }
                rift_syntax::Mapped::Touched => false,
            }
        }
        let binding = &mut self.binding;
        (self.path != path
            || (moved(&mut binding.range, shift)
                && [
                    &mut binding.local,
                    &mut binding.exported,
                    &mut binding.source,
                ]
                .into_iter()
                .flatten()
                .all(|range| moved(range, shift))))
            && (self.target_path != path
                || self
                    .target_range
                    .as_mut()
                    .is_none_or(|range| moved(range, shift)))
    }
}

/// Extension naming the invocation and definition of a statically expanded Rust macro item.
pub(crate) const RUST_MACRO_EXPANSION: &str = "org.rift.rust-macro-expansion";

/// Where a statically expanded Rust macro declaration came from, in one source file.
#[derive(Clone, Debug)]
pub(crate) struct RustMacroExpansion {
    /// Source path holding both the invocation and the definition.
    pub(crate) path: String,
    /// The written invocation.
    pub(crate) invocation: rift_syntax::ByteRange,
    /// The name of the selected `macro_rules!` definition.
    pub(crate) definition: rift_syntax::ByteRange,
}

/// Established declaration anchors and explicit export bindings from one selected inventory.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparedModule {
    pub(crate) anchors: Anchors,
    pub(crate) scoped_anchors: BTreeMap<String, Arc<ScopedIdentityAnchors>>,
    /// The module addressed by each admitted Cargo crate root.
    pub(crate) rust_package_roots: BTreeMap<String, SymbolAddress>,
    /// The module of each Rust file a captured library's module tree reaches.
    pub(crate) rust_modules: BTreeMap<String, SymbolAddress>,
    pub(crate) rust_packages: Arc<BTreeMap<String, String>>,
    /// Rust units with an authored module declaration and a unique checked source.
    pub(crate) rust_module_sources: BTreeSet<String>,
    /// Written declarations selected by a verified Rust macro.
    pub(crate) rust_macro_items: BTreeMap<String, Vec<rift_syntax::SyntaxSymbol>>,
    /// Invocation and selected definition of each declaration a local Rust macro generated.
    pub(crate) rust_macro_expansions: BTreeMap<SymbolAddress, RustMacroExpansion>,
    /// Scopes of each Rust file where its crate replaces a prelude attribute macro.
    pub(crate) rust_replaced_scopes: BTreeMap<String, rift_syntax::RustReplacedScopes>,
    /// Separate logical Rust owners of the same checked physical source.
    pub(crate) shared_rust_modules: BTreeMap<String, Vec<rust::SharedRustModule>>,
    pub(crate) public_names: BTreeMap<String, BTreeSet<String>>,
    /// Observed `CommonJS` files with a checked synchronized export object.
    pub(crate) commonjs_modules: BTreeSet<String>,
    pub(crate) mappings: BTreeMap<String, BTreeMap<String, rift_syntax::LogicalDeclaration>>,
    pub(crate) exports: Vec<ExportBinding>,
    pub(crate) alias_visibilities: BTreeMap<SymbolAddress, String>,
    pub(crate) unresolved_exports: bool,
    /// An export lookup could not reserve memory. Its namespace needs another pass.
    pub(crate) limited_exports: bool,
    /// Files with restricted declarations, with the names that stay public through a
    /// loaded ambient module.
    pub(crate) unreached_modules: BTreeMap<String, BTreeSet<String>>,
    /// Unloaded ambient roots in otherwise deep-importable files. Their names and
    /// members stay private without restricting the file's own module or exports.
    pub(crate) withdrawn_ambient_roots: BTreeMap<String, BTreeSet<String>>,
    /// Original file paths no module reaches by construction: their declarations carry
    /// no identity because the language assigns none there, not because analysis failed.
    pub(crate) outside_modules: BTreeSet<String>,
    /// The crate of each Rust file one library namespace reaches. A file several crates
    /// share, or one no library walk reaches, has no entry.
    pub(crate) rust_crates: BTreeMap<String, String>,
    pub(crate) binding_dependents: Arc<BTreeMap<String, BTreeSet<String>>>,
}

impl PreparedModule {
    /// The names of each restricted file that stay public: loaded ambient modules,
    /// and names an alias of a reached file exposes, with `.`
    /// for a file exposed whole.
    ///
    /// A whole-file exposure exposes that file's own aliases in turn. Each file becomes
    /// reached at most once, so the walk reads every export at most once.
    pub(crate) fn exposed_names(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut exposed = self.unreached_modules.clone();
        if exposed.is_empty() {
            return exposed;
        }
        let mut exports = BTreeMap::<&str, Vec<&ExportBinding>>::new();
        for export in &self.exports {
            exports
                .entry(export.path.as_str())
                .or_default()
                .push(export);
        }
        let mut reached = exports
            .keys()
            .copied()
            .filter(|path| !self.unreached_modules.contains_key(*path))
            .collect::<Vec<_>>();
        while let Some(path) = reached.pop() {
            for export in exports.remove(path).into_iter().flatten() {
                let Some(names) = exposed.get_mut(&export.target_path) else {
                    continue;
                };
                names.insert(export.target_qualified_name.clone());
                if export.target_qualified_name == "." {
                    reached.push(export.target_path.as_str());
                }
            }
        }
        exposed
    }
}

#[rift_tracing::timed("analysis.placed_aliases", component = "analysis")]
pub(crate) fn placed_aliases(
    input: &ModulePlacementInput<'_>,
    prepared: &mut PreparedModule,
    selected: &[SelectedFile<'_>],
    placements: &[&rift_syntax::DocumentPlacement],
    captured: Option<crate::static_resolution::ReexportCapture<'_>>,
    invalid: impl Fn() -> rift_error::RiftError,
) -> Result<BTreeMap<String, Vec<rift_syntax::PlacedAlias>>, rift_error::RiftError> {
    crate::static_resolution::prepare_javascript_reexports(
        input, prepared, selected, placements, captured,
    );
    let positions = selected
        .iter()
        .enumerate()
        .map(|(index, file)| (file.path.as_str(), index))
        .collect::<BTreeMap<_, _>>();
    let mut aliases = BTreeMap::<String, Vec<rift_syntax::PlacedAlias>>::new();
    for export in &prepared.exports {
        let source = *positions.get(export.path.as_str()).ok_or_else(&invalid)?;
        let range = export.binding.range;
        let bytes = usize::try_from(range.start)
            .ok()
            .zip(usize::try_from(range.end).ok())
            .filter(|(start, end)| start < end)
            .and_then(|(start, end)| selected[source].source.get(start..end));
        if bytes.is_none() {
            return Err(invalid());
        }
        let (target_identity, module_target, target_source) =
            if export.target_owner == input.namespace().address_namespace() {
                let target = *positions
                    .get(export.target_path.as_str())
                    .ok_or_else(&invalid)?;
                let placement = placements.get(target).ok_or_else(&invalid)?;
                // An alias must name the contribution of the module it imports.
                let projected = prepared
                    .shared_rust_modules
                    .get(&export.target_path)
                    .into_iter()
                    .flatten()
                    .find(|module| {
                        module.anchors().get(&export.target_qualified_name) == Some(&export.target)
                    })
                    .map(|module| module.provider_path(placement.identity_path()));
                let path = projected
                    .as_deref()
                    .unwrap_or_else(|| placement.identity_path());
                (
                    rift_core::declaration_address(
                        &selected[target].syntax.language().identity_segment(),
                        path,
                        &export.target_qualified_name,
                        export.target_ordinal,
                    ),
                    (export.target_qualified_name == ".")
                        .then(|| Box::<str>::from(export.target_path.as_str())),
                    export
                        .target_range
                        .map(|range| rift_core::SourceRange::new(range.start, range.end))
                        .transpose()?
                        .map(|range| {
                            rift_core::DeclarationBinding::new(placement.unit().clone(), range)
                        }),
                )
            } else {
                (export.target.as_str().to_owned(), None, None)
            };
        aliases
            .entry(export.path.clone())
            .or_default()
            .push(rift_syntax::PlacedAlias {
                name: export.name.clone(),
                qualified_name: export.qualified_name.clone(),
                identity: export.identity.clone(),
                target_identity,
                target_source,
                module_target,
                range,
                visibility: prepared.alias_visibilities.get(&export.identity).cloned(),
            });
    }
    Ok(aliases)
}

/// Prepares module assignments once over the admitted selected-file inventory.
pub(super) fn prepare(
    input: &ExactPackageInput<'_>,
    selected: &[SelectedFile<'_>],
) -> PreparedModule {
    prepare_context(&input.module_placement_input(), selected)
}

/// What one build manifest requests of the file system, read from its text alone. A caller
/// that keeps it with the manifest parses the manifest once.
#[derive(Debug)]
pub struct BuildPathRequest(RequestedPaths);

#[derive(Debug)]
enum RequestedPaths {
    /// The manifest names every path.
    Named(Vec<rift_protocol::read::ProjectPath>),
    /// The packages among the selected files join the paths the manifest names.
    WithPackages(python::PackagePaths),
}

impl BuildPathRequest {
    /// Whether the file at `path` can request a path; any other file requests none.
    #[must_use]
    pub fn is_manifest(path: &rift_core::ProjectPath) -> bool {
        matches!(
            path.as_str().rsplit('/').next(),
            Some("package.json" | "pyproject.toml" | "Cargo.toml")
        )
    }

    /// Parses `manifest`; `None` when it requests nothing.
    #[must_use]
    pub fn read(
        manifest: crate::PackageSource<'_>,
        syntax: rift_syntax::SyntaxLimits,
    ) -> Option<Self> {
        typescript::build_paths(manifest, syntax.source_bytes_max())
            .map(RequestedPaths::Named)
            .or_else(|| python::requested_paths(manifest, syntax))
            .or_else(|| {
                rust::build_paths(manifest, syntax.source_bytes_max()).map(RequestedPaths::Named)
            })
            .map(Self)
    }

    /// Whether selecting the paths requires discovering packages among the sources.
    #[must_use]
    pub const fn needs_files(&self) -> bool {
        matches!(self.0, RequestedPaths::WithPackages(_))
    }

    /// The requested paths beside the selected `files`.
    #[must_use]
    pub fn paths(
        &self,
        files: &[crate::PackageSource<'_>],
    ) -> Option<Cow<'_, [rift_protocol::read::ProjectPath]>> {
        match &self.0 {
            RequestedPaths::Named(paths) => Some(Cow::Borrowed(paths)),
            RequestedPaths::WithPackages(packages) => packages.paths(files).map(Cow::Owned),
        }
    }
}

/// Requests the path states that decide a build manifest's import roots or entry, without
/// using selected-file absence as evidence.
#[must_use]
pub fn build_paths(
    metadata: crate::PackageSource<'_>,
    files: &[crate::PackageSource<'_>],
    syntax: rift_syntax::SyntaxLimits,
) -> Option<Vec<rift_protocol::read::ProjectPath>> {
    BuildPathRequest::read(metadata, syntax)?
        .paths(files)
        .map(Cow::into_owned)
}

pub(crate) fn rust_configuration_is_valid(flags: &[&str]) -> bool {
    rust::configuration::valid_flags(flags)
}

pub(crate) fn library(input: &ModulePlacementInput<'_>) -> Option<(String, String)> {
    rust::library(input)
}

pub(crate) fn prepare_context(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
) -> PreparedModule {
    let (prepared, rust) = prepare_partitions(
        || typescript::prepare(input, selected),
        || rust::prepare(input, selected),
    );
    finish_context(input, selected, prepared, rust, None, &|| false)
        .expect("package preparation cannot be cancelled")
        .0
}

fn prepare_partitions<T: Send, R: Send>(
    typescript: impl FnOnce() -> T + Send,
    rust: impl FnOnce() -> R + Send,
) -> (T, R) {
    #[cfg(feature = "parallel")]
    {
        let budget = crate::ResolutionBudget::current();
        rayon::join(|| budget.enter(typescript), || budget.enter(rust))
    }
    #[cfg(not(feature = "parallel"))]
    {
        (typescript(), rust())
    }
}

type HeldDocumentAnchors<'a> =
    dyn Fn(&SelectedFile<'_>) -> Option<Arc<rift_syntax::DocumentPlacement>> + 'a;

/// The files of a captured workspace, and what an earlier capture of it prepared from them.
struct CapturedWorkspace<'a> {
    documents: &'a [&'a crate::IndexedFile],
    python: Option<&'a PythonModuleCache>,
    anchors: &'a HeldDocumentAnchors<'a>,
}

/// Joins the Rust and TypeScript namespaces, then places Python, JVM and file-based declarations.
///
/// Without a `workspace` the preparation is one package's, whose projection also reads the
/// names a public Python class inherits; a workspace build reads none.
#[rift_tracing::timed("analysis.joined_namespace", component = "analysis")]
fn finish_context(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    mut prepared: PreparedModule,
    rust: PreparedModule,
    workspace: Option<&CapturedWorkspace<'_>>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(PreparedModule, Option<Arc<PythonModuleCache>>), rift_error::RiftError> {
    prepared.anchors.extend(rust.anchors);
    prepared.scoped_anchors.extend(rust.scoped_anchors);
    prepared.rust_package_roots = rust.rust_package_roots;
    prepared.rust_modules = rust.rust_modules;
    prepared.rust_packages = rust.rust_packages;
    prepared.rust_module_sources = rust.rust_module_sources;
    prepared.rust_macro_items = rust.rust_macro_items;
    prepared.rust_macro_expansions = rust.rust_macro_expansions;
    prepared.rust_replaced_scopes = rust.rust_replaced_scopes;
    prepared.public_names.extend(rust.public_names);
    prepared.shared_rust_modules = rust.shared_rust_modules;
    prepared.exports.extend(rust.exports);
    prepared.alias_visibilities.extend(rust.alias_visibilities);
    prepared.unresolved_exports |= rust.unresolved_exports;
    prepared.limited_exports |= rust.limited_exports;
    prepared.outside_modules.extend(rust.outside_modules);
    prepared.rust_crates = rust.rust_crates;
    if prepared.binding_dependents.is_empty() {
        prepared.binding_dependents = rust.binding_dependents;
    } else {
        for (path, dependents) in rust.binding_dependents.iter() {
            Arc::make_mut(&mut prepared.binding_dependents)
                .entry(path.clone())
                .or_default()
                .extend(dependents.iter().cloned());
        }
    }
    let captured = input
        .files()
        .iter()
        .map(|source| (source.path().as_str(), *source))
        .collect::<BTreeMap<_, _>>();
    let python = prepare_python(input, selected, &captured, workspace, &mut prepared);
    jvm::prepare(input, selected, &mut prepared, workspace);
    prepare_documents(
        input,
        selected,
        &captured,
        &mut prepared,
        workspace,
        cancelled,
    )?;
    Ok((prepared, python))
}

/// Places the Python files at their modules, with their re-exports. A captured file whose
/// facts and module are those `workspace` holds keeps what was prepared from them.
#[rift_tracing::timed("analysis.python_namespace", component = "analysis")]
fn prepare_python(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    captured: &BTreeMap<&str, crate::PackageSource<'_>>,
    workspace: Option<&CapturedWorkspace<'_>>,
    prepared: &mut PreparedModule,
) -> Option<Arc<PythonModuleCache>> {
    let is_python = |file: &SelectedFile<'_>| {
        ShippedLanguage::of(file.syntax.language()) == Some(ShippedLanguage::Python)
    };
    if !selected.iter().any(is_python) {
        return None;
    }
    let mut roots = input.import_roots().to_vec();
    for root in python::import_roots(input) {
        if root.origin() == PackageImportRootOrigin::EggInfo {
            // An explicit root also has to respect the archive's file inventory.
            roots.clear();
            roots.push(root);
        } else if !roots.iter().any(|accepted| {
            accepted.prefix() == root.prefix() && accepted.modules() == root.modules()
        }) {
            roots.push(root);
        }
    }
    if roots.is_empty()
        && let Some(root) = python::stub_wheel_root(input)
    {
        roots.push(root);
    }
    let roots_accepted = crate::input::validate_roots(&roots)
        .and_then(|()| {
            crate::input::validate_runtime_roots(
                input.namespace(),
                input.language(),
                input.files(),
                &roots,
            )
        })
        .is_ok();
    let mut ordinary_python_paths = BTreeSet::new();
    if roots_accepted
        && roots
            .iter()
            .any(|root| root.origin() == PackageImportRootOrigin::Wheel)
    {
        ordinary_python_paths.extend(captured.iter().filter_map(|(path, source)| {
            if python_script_origin(input, *source).is_some() {
                return None;
            }
            PythonExtension::split(path).map(|(base, _)| base)
        }));
    }
    let projects = python::project_directories(input);
    let mut cache = python::cache::Preparation::new(input, workspace);
    let mut files = Vec::new();
    for (position, file) in selected.iter().enumerate() {
        if !is_python(file) {
            continue;
        }
        let path = file.path.as_str();
        let placed = captured
            .get(path)
            .filter(|_| roots_accepted)
            .filter(|source| input.source_identity(**source) == file.identity)
            .and_then(|source| {
                let module = python_file_module(
                    input,
                    file.syntax,
                    *source,
                    &roots,
                    &ordinary_python_paths,
                    &projects,
                )?;
                Some(cache.file(input, (position, file), *source, module))
            });
        let anchors = placed
            .as_ref()
            .map_or_else(Arc::default, |file| Arc::clone(file.anchors()));
        prepared.anchors.insert(path.to_owned(), anchors);
        files.extend(placed.map(|file| (path, file)));
    }
    python::prepare_exports(input, selected, &files, workspace.is_none(), prepared);
    cache.finish()
}

fn prepare_documents(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    captured: &BTreeMap<&str, crate::PackageSource<'_>>,
    prepared: &mut PreparedModule,
    workspace: Option<&CapturedWorkspace<'_>>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), rift_error::RiftError> {
    let mut reused = 0usize;
    for file in selected {
        if cancelled() {
            return rift_error::errors::index::workspace_cancelled().fail();
        }
        let Some(language) = file.syntax.shipped_language() else {
            continue;
        };
        let native = match language {
            ShippedLanguage::C | ShippedLanguage::Cpp | ShippedLanguage::Cython => true,
            ShippedLanguage::Markdown
            | ShippedLanguage::Json
            | ShippedLanguage::Jsonc
            | ShippedLanguage::Yaml
            | ShippedLanguage::Toml
            | ShippedLanguage::Css
            | ShippedLanguage::Html
            | ShippedLanguage::HtmlAngular
            | ShippedLanguage::Vue
            | ShippedLanguage::Svelte => false,
            _ => continue,
        };
        // Selection pairs the syntax facts with the bytes they were parsed from.
        let path = file.path.as_str();
        if file.syntax.source_identity().is_none()
            || captured
                .get(path)
                .is_none_or(|source| source.text().len() != file.source.len())
        {
            continue;
        }
        if let Some(held) = workspace.and_then(|workspace| (workspace.anchors)(file)) {
            if let Some(anchors) = held.shared_identity_anchors() {
                prepared
                    .anchors
                    .insert(path.to_owned(), Arc::clone(anchors));
            }
            if let Some(scoped) = held.shared_scoped_identity_anchors() {
                prepared
                    .scoped_anchors
                    .insert(path.to_owned(), Arc::clone(scoped));
            }
            reused += 1;
            continue;
        }
        place_document(input, file, language, native, prepared, cancelled)?;
    }
    rift_tracing::debug!(
        component = "analysis",
        operation = "analysis.document_namespace",
        reused,
        "Prepared document modules"
    );
    Ok(())
}

fn place_document(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    language: ShippedLanguage,
    native: bool,
    prepared: &mut PreparedModule,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), rift_error::RiftError> {
    let Some(invalid) = errors::invalid_declarations(file, input.syntax()) else {
        return Ok(());
    };
    let module = |symbol: &SyntaxSymbol| {
        symbol
            .kinds
            .contains(&rift_protocol::read::SymbolKind::Module)
    };
    let omitted = |symbol: &SyntaxSymbol| {
        (!module(symbol) && invalid.contains(&symbol.item_range))
            || (language == ShippedLanguage::Html && symbol.is_unaddressed_html_markup())
    };
    let mut ordinary = BTreeSet::new();
    let mut tags = BTreeSet::new();
    let mut separate = BTreeSet::new();
    if matches!(language, ShippedLanguage::C | ShippedLanguage::Html) || !invalid.is_empty() {
        for symbol in file.syntax.symbols() {
            if cancelled() {
                return rift_error::errors::index::workspace_cancelled().fail();
            }
            if omitted(symbol) {
                // A script function called main must not give <main> its address.
                separate.insert(symbol.qualified_name.as_str());
            } else if language == ShippedLanguage::C && symbol.is_c_ordinary_identifier() {
                ordinary.insert(symbol.qualified_name.as_str());
            } else if language == ShippedLanguage::C && symbol.is_c_tag() {
                tags.insert(symbol.qualified_name.as_str());
            }
        }
    }
    let path = file.path.as_str();
    let mut anchors = BTreeMap::new();
    let mut scoped = ScopedIdentityAnchors::new();
    let mut cpp_kinds = BTreeMap::new();
    for symbol in file.syntax.symbols() {
        if cancelled() {
            return rift_error::errors::index::workspace_cancelled().fail();
        }
        if omitted(symbol) {
            continue;
        }
        let name = &symbol.qualified_name;
        // C keeps the ordinary name and separates tags and macros. In C++
        // each kind after the first gets its own address for all its sites.
        let marker = if language == ShippedLanguage::Cpp {
            let kind = symbol.cpp_identity_kind();
            let first = cpp_kinds.entry(name.as_str()).or_insert(kind);
            (*first != kind).then_some(kind)
        } else if symbol.is_c_macro()
            && (ordinary.contains(name.as_str()) || tags.contains(name.as_str()))
        {
            Some("macro")
        } else {
            (symbol.is_c_tag() && ordinary.contains(name.as_str())).then_some("tag")
        };
        let by_ordinal = marker.is_some() || separate.contains(name.as_str());
        if !by_ordinal && anchors.contains_key(name) {
            continue;
        }
        let members = if module(symbol) {
            Vec::new()
        } else if native {
            native_members(symbol, marker)
        } else {
            vec![name.clone()]
        };
        let file_path = SymbolPath::file(path, members);
        let Ok(address) = symbol_address(input.namespace(), file.syntax.language(), &file_path)
        else {
            continue;
        };
        if by_ordinal {
            scoped
                .entry(name.clone())
                .or_default()
                .insert(symbol.declaration_ordinal, address);
        } else {
            anchors.insert(name.clone(), address);
        }
    }
    if !scoped.is_empty() {
        prepared
            .scoped_anchors
            .insert(path.to_owned(), scoped.into());
    }
    if !anchors.is_empty() {
        prepared.anchors.insert(path.to_owned(), anchors.into());
    }
    Ok(())
}

fn native_members(symbol: &SyntaxSymbol, marker: Option<&str>) -> Vec<String> {
    // Split only the scope. An include file name can itself contain ::.
    let scope = symbol
        .qualified_name
        .strip_suffix(symbol.name.as_str())
        .and_then(|s| s.strip_suffix("::"));
    let mut name = symbol.name.clone();
    if let Some(marker) = marker {
        name.push('#');
        name.push_str(marker);
    }
    scope
        .into_iter()
        .flat_map(|scope| scope.split("::"))
        .map(str::to_owned)
        .chain(std::iter::once(name))
        .collect()
}

/// The module a selected Python file is imported as, or its script path when it has none.
/// `None` when the facts are not those of the captured source, or nothing places the file.
fn python_file_module(
    input: &ModulePlacementInput<'_>,
    syntax: &SyntaxFacts,
    source: crate::PackageSource<'_>,
    roots: &[PackageImportRoot],
    ordinary_python_paths: &BTreeSet<&str>,
    projects: &BTreeSet<&str>,
) -> Option<Vec<String>> {
    if ShippedLanguage::of(syntax.language()) != Some(ShippedLanguage::Python)
        || syntax.source_identity() != Some(&input.source_identity(source))
    {
        return None;
    }
    let path = source.path().as_str();
    let local_fallback = input.namespace().is_local() && input.import_roots().is_empty();
    python_script_origin(input, source)
        .map(|original| vec![format!("./{original}")])
        .or_else(|| python_module_with_inventory(path, roots, ordinary_python_paths))
        .or_else(|| selected_python_script(input, source, roots).then(|| vec![format!("./{path}")]))
        .or_else(|| {
            // No import statement can name a project file whose path is no module path, so it is
            // addressed by that path. The suffix keeps that address apart from every module.
            local_fallback
                .then(|| python::local_module(projects, path))?
                .or_else(|| PythonExtension::split(path).map(|_| vec![format!("./{path}")]))
        })
}

/// The addresses of the declarations one Python file makes as `module`.
///
/// An address follows from the module and the qualified name, so one an earlier state of the
/// file made as the same module, in `known`, is taken as it is.
fn python_anchors(
    input: &ModulePlacementInput<'_>,
    syntax: &SyntaxFacts,
    source: crate::PackageSource<'_>,
    module: &[String],
    known: Option<&BTreeMap<String, SymbolAddress>>,
) -> BTreeMap<String, SymbolAddress> {
    let mut anchors = BTreeMap::new();
    for symbol in syntax.symbols() {
        if (symbol.is_python_parameter()
            || symbol.is_python_loop_binding()
            || symbol.is_python_assignment_expression_binding()
            || python::is_scoped_alias(symbol)
            || symbol.is_python_comprehension_binding())
            && (input.release_version().is_none()
                || !matches!(
                    input.namespace(),
                    rift_protocol::identity::SymbolNamespace::Package { .. }
                ))
        {
            continue;
        }
        let declarations = if symbol.kind == "module" {
            Vec::new()
        } else {
            let Some(name) = python_declaration_name(symbol) else {
                continue;
            };
            let expression = if symbol.is_python_comprehension_binding() {
                Some("$comprehension#")
            } else if symbol.is_python_lambda_parameter() {
                Some("$lambda#")
            } else {
                None
            };
            let names = if let Some(expression) = expression {
                let Some(names) = python_expression_binding_path(symbol, &name, expression) else {
                    continue;
                };
                names
            } else {
                let names = name.split('.').collect::<Vec<_>>();
                if symbol.qualified_name != name
                    || !names.iter().all(|name| python_identifier_is_valid(name))
                {
                    continue;
                }
                names
            };
            if let Some(identity) = known.and_then(|known| known.get(&symbol.qualified_name)) {
                anchors.insert(symbol.qualified_name.clone(), identity.clone());
                continue;
            }
            names.into_iter().map(str::to_owned).collect()
        };
        let path = if let [script] = module
            && let Some(file) = script.strip_prefix("./")
        {
            SymbolPath::file(file, declarations)
        } else {
            SymbolPath::declaration(module.to_vec(), declarations)
        };
        let Ok(identity) = crate::PackageAnalyzer::symbol_address(
            &(input.namespace().clone()),
            syntax.language(),
            &path,
        ) else {
            continue;
        };
        anchors.insert(symbol.qualified_name.clone(), identity);
    }
    let file = SelectedFile {
        path: source.path(),
        source: source.text(),
        syntax,
        identity: input.source_identity(source),
    };
    retain_valid_declarations(input, &file, anchors)
}

/// One archive script explicitly selected through a synthetic Python analysis suffix.
fn python_script_origin<'source>(
    input: &ModulePlacementInput<'_>,
    source: crate::PackageSource<'source>,
) -> Option<&'source str> {
    let SymbolNamespace::Package { manager, .. } = input.namespace() else {
        return None;
    };
    let physical = source.source_unit()?;
    let original = physical.key().as_str();
    (manager == "pypi"
        && physical.source_owner()? == &input.namespace().address_namespace()
        && crate::input::observed_origin(source.origin()?)?.0 == *input.namespace()
        && source.origin()?.source_kind() == rift_protocol::read::SourceKind::Authored
        && PythonExtension::split(original).is_none()
        && source
            .path()
            .as_str()
            .strip_suffix(PythonExtension::Py.as_str())?
            == original)
        .then_some(original)
}

/// A selected Python script with a hyphenated filename under an established package.
fn selected_python_script(
    input: &ModulePlacementInput<'_>,
    source: crate::PackageSource<'_>,
    roots: &[PackageImportRoot],
) -> bool {
    let SymbolNamespace::Package { manager, .. } = input.namespace() else {
        return false;
    };
    let path = source.path().as_str();
    let Some((directory, stem)) = path
        .strip_suffix(PythonExtension::Py.as_str())
        .and_then(|path| path.rsplit_once('/'))
    else {
        return false;
    };
    manager == "pypi"
        && stem.contains('-')
        && stem.split(['-', '.']).all(python_identifier_is_valid)
        && source.source_unit().is_none_or(|unit| {
            unit.source_owner() == Some(&input.namespace().address_namespace())
                && unit.key().as_str() == path
                && source.origin().is_some_and(|origin| {
                    origin.source_kind() == rift_protocol::read::SourceKind::Authored
                        && crate::input::observed_origin(origin)
                            .is_some_and(|(owner, _)| &owner == input.namespace())
                })
        })
        && roots.iter().any(|root| {
            root.admits(path)
                && !matches!(
                    root.origin(),
                    PackageImportRootOrigin::PyModules | PackageImportRootOrigin::Runtime
                )
                && python_path_under_root(root, directory).is_some_and(|relative| {
                    relative.split('/').all(python_identifier_is_valid)
                        && python_root_contains_directory(root, &relative.replace('/', "."))
                })
        })
}

fn python_declaration_name(symbol: &rift_syntax::SyntaxSymbol) -> Option<String> {
    if !python_identifier_is_valid(&symbol.name) {
        return None;
    }
    match symbol.container.as_deref() {
        Some(container) if container.split('.').all(python_identifier_is_valid) => {
            Some(format!("{container}.{}", symbol.name))
        }
        Some(_) => None,
        None => Some(symbol.name.clone()),
    }
}

/// The checked expression scope before its ordinary Python binding name.
fn python_expression_binding_path<'a>(
    symbol: &'a rift_syntax::SyntaxSymbol,
    ordinary: &str,
    expression: &str,
) -> Option<Vec<&'a str>> {
    let parent = ordinary.strip_suffix(symbol.name.as_str())?;
    let prefix = symbol.qualified_name.strip_prefix(parent)?;
    let (scope, name) = prefix.split_once('.')?;
    let position = scope.strip_prefix(expression)?;
    if name != symbol.name.as_str()
        || position.is_empty()
        || !position.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(symbol.qualified_name.split('.').collect())
}

#[cfg(test)]
fn python_module(path: &str, roots: &[PackageImportRoot]) -> Option<Vec<String>> {
    python_module_with_inventory(path, roots, &BTreeSet::new())
}

fn python_module_with_inventory(
    path: &str,
    roots: &[PackageImportRoot],
    ordinary_python_paths: &BTreeSet<&str>,
) -> Option<Vec<String>> {
    let mut modules = BTreeSet::new();
    for root in roots {
        if !root.admits(path) {
            continue;
        }
        let Some(relative) = python_path_under_root(root, path) else {
            continue;
        };
        let Some((base, extension)) = PythonExtension::split(relative) else {
            continue;
        };
        let mut parts = base.split('/').collect::<Vec<_>>();
        // A stub-only wheel uses a physical -stubs directory for the admitted module.
        // Its declarations keep their original stub source paths.
        if root.origin() == PackageImportRootOrigin::Wheel
            && extension.is_stub()
            && let Some((first, nested)) = parts.split_first_mut()
            && !nested.is_empty()
            && let Some(module) = (*first).strip_suffix("-stubs")
        {
            if has_ordinary_python_root(root, module, ordinary_python_paths) {
                continue;
            }
            *first = module;
        }
        if matches!(
            root.origin(),
            PackageImportRootOrigin::Packages | PackageImportRootOrigin::Setuptools
        ) && !parts.split_last().is_some_and(|(module, directory)| {
            if directory.is_empty() {
                root.setuptools_py_modules()
                    .iter()
                    .any(|name| name == module)
            } else {
                python_root_contains_directory(root, &directory.join("."))
            }
        }) {
            continue;
        }
        if parts
            .last()
            .is_some_and(|part| rift_syntax::PythonName::DunderInit.matches(part))
        {
            parts.pop();
        }
        if parts.is_empty() || !parts.iter().all(|part| python_identifier_is_valid(part)) {
            continue;
        }
        let spelling = parts.join(".");
        if !python_root_contains_module(root, &spelling) {
            continue;
        }
        modules.insert(parts.into_iter().map(str::to_owned).collect::<Vec<_>>());
    }
    (modules.len() == 1)
        .then(|| modules.into_iter().next())
        .flatten()
}

fn python_path_under_root<'path>(root: &PackageImportRoot, path: &'path str) -> Option<&'path str> {
    match root.prefix() {
        Some(prefix) => path.strip_prefix(prefix.as_str())?.strip_prefix('/'),
        None => Some(path),
    }
}

fn python_root_contains_module(root: &PackageImportRoot, spelling: &str) -> bool {
    root.origin() == PackageImportRootOrigin::Runtime
        || root.modules().iter().any(|module| {
            let member = spelling
                .strip_prefix(module.as_str())
                .and_then(|tail| tail.strip_prefix('.'));
            spelling == module
                || match root.origin() {
                    PackageImportRootOrigin::PyModules => false,
                    PackageImportRootOrigin::Packages | PackageImportRootOrigin::Setuptools => {
                        member.is_some_and(|member| !member.contains('.'))
                            && root.setuptools_packages().contains(module)
                    }
                    PackageImportRootOrigin::Wheel
                    | PackageImportRootOrigin::EggInfo
                    | PackageImportRootOrigin::Flit
                    | PackageImportRootOrigin::Pdm
                    | PackageImportRootOrigin::Runtime => member.is_some(),
                }
        })
}

/// A directory whose Python sources the root places: a literal package list places only the
/// directories it names.
fn python_root_contains_directory(root: &PackageImportRoot, spelling: &str) -> bool {
    if matches!(
        root.origin(),
        PackageImportRootOrigin::Packages | PackageImportRootOrigin::Setuptools
    ) {
        return root
            .setuptools_packages()
            .iter()
            .any(|module| module == spelling);
    }
    python_root_contains_module(root, spelling)
}

/// Selected ordinary source under this import root makes the layout non-stub-only.
fn has_ordinary_python_root(
    root: &PackageImportRoot,
    module: &str,
    paths: &BTreeSet<&str>,
) -> bool {
    let base = root
        .prefix()
        .map_or_else(|| module.to_owned(), |prefix| format!("{prefix}/{module}"));
    if paths.contains(base.as_str()) {
        return true;
    }
    let directory = base + "/";
    paths
        .range::<str, _>((Included(directory.as_str()), Unbounded))
        .next()
        .is_some_and(|path| path.starts_with(&directory))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PackageImportRootOrigin;
    use rift_core::ProjectPath;

    fn root(
        prefix: Option<&str>,
        modules: &[&str],
        origin: PackageImportRootOrigin,
    ) -> PackageImportRoot {
        PackageImportRoot::new(
            prefix.map(|path| ProjectPath::new(path.to_owned()).expect("source prefix")),
            modules.iter().map(|module| (*module).to_owned()).collect(),
            origin,
        )
        .expect("verified import root")
    }

    #[test]
    fn wheel_and_source_roots_name_same_module_without_rewriting_paths() {
        let wheel = [root(
            None,
            &["six", "click"],
            PackageImportRootOrigin::Wheel,
        )];
        let six_source = [root(None, &["six"], PackageImportRootOrigin::PyModules)];
        let click_source = [root(Some("src"), &["click"], PackageImportRootOrigin::Flit)];
        assert_eq!(
            python_module("six.py", &wheel),
            Some(vec!["six".to_owned()])
        );
        assert_eq!(
            python_module("six.pyi", &six_source),
            Some(vec!["six".to_owned()])
        );
        assert_eq!(
            python_module("click/core.py", &wheel),
            python_module("src/click/core.pyi", &click_source)
        );
        assert_eq!(
            python_module("src/click/__init__.py", &click_source),
            Some(vec!["click".to_owned()])
        );
        assert_eq!(
            python_module("src/click/core.py", &wheel),
            None,
            "src is not stripped without an accepted root"
        );
        assert_eq!(
            python_module("src2/click/core.py", &click_source),
            None,
            "prefix ends at a path boundary"
        );
    }

    #[test]
    fn moved_sources_and_equal_basenames_keep_module_boundaries() {
        let first = [root(
            Some("src"),
            &["alpha", "beta"],
            PackageImportRootOrigin::Flit,
        )];
        let moved = [root(
            Some("lib"),
            &["alpha", "beta"],
            PackageImportRootOrigin::Flit,
        )];
        assert_eq!(
            python_module("src/alpha/core.py", &first),
            python_module("lib/alpha/core.py", &moved)
        );
        assert_ne!(
            python_module("src/alpha/core.py", &first),
            python_module("src/beta/core.py", &first)
        );
        assert_eq!(python_module("src/alphabeta/core.py", &first), None);
        assert_eq!(python_module("src/alpha/core.txt", &first), None);
        assert_eq!(python_module("src/alpha/../core.py", &first), None);
    }

    #[test]
    fn unknown_and_competing_roots_cannot_establish_module() {
        assert_eq!(python_module("click/core.py", &[]), None);
        let roots = [
            root(None, &["alpha"], PackageImportRootOrigin::Wheel),
            root(Some("alpha"), &["core"], PackageImportRootOrigin::Flit),
        ];
        assert_eq!(python_module("alpha/core.py", &roots), None);
    }

    #[test]
    fn explicit_modules_do_not_establish_package_children() {
        let modules = [root(None, &["main"], PackageImportRootOrigin::PyModules)];
        assert_eq!(
            python_module("main.py", &modules),
            Some(vec!["main".to_owned()])
        );
        assert_eq!(
            python_module("main.pyi", &modules),
            Some(vec!["main".to_owned()])
        );
        assert_eq!(python_module("main/child.py", &modules), None);
        for origin in [
            PackageImportRootOrigin::Wheel,
            PackageImportRootOrigin::Flit,
            PackageImportRootOrigin::Pdm,
        ] {
            let packages = [root(None, &["main"], origin)];
            assert_eq!(
                python_module("main/child.py", &packages),
                Some(vec!["main".to_owned(), "child".to_owned()])
            );
        }
    }

    #[test]
    fn wheel_data_roots_admit_only_selected_import_trees() {
        let roots = [root(
            Some("six-1.17.0.data/purelib"),
            &["six"],
            PackageImportRootOrigin::Wheel,
        )];
        assert_eq!(
            python_module("six-1.17.0.data/purelib/six.py", &roots),
            Some(vec!["six".to_owned()])
        );
        assert_eq!(
            python_module("six-1.17.0.data/scripts/six.py", &roots),
            None
        );
        assert_eq!(python_module("six-1.17.0.data/data/six.py", &roots), None);
    }
}

#[cfg(test)]
mod runtime_tests;

/// The module of the Python file at `path` by its place alone, where `projects` are the folders
/// with a `pyproject.toml`, the root one spelled empty. A manifest that selects modules can
/// decide otherwise: [`BuildPathRequest::read`] tells one.
#[must_use]
pub fn python_module_by_place(projects: &BTreeSet<&str>, path: &str) -> Option<Vec<String>> {
    python::local_module(projects, path)
}

/// The files above one source path that module placement reads for it.
#[must_use]
pub fn module_context_paths(path: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let is_python = PythonExtension::split(path).is_some();
    let mut directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    loop {
        paths.push(rust::manifest_path(directory));
        paths.push(typescript::manifest_path(directory));
        paths.push(if directory.is_empty() {
            ".npmrc".to_owned()
        } else {
            format!("{directory}/.npmrc")
        });
        if is_python {
            paths.extend(python::context_paths(directory));
        }
        if directory.is_empty() {
            break;
        }
        directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
    paths
}

pub(crate) fn module_source_paths(
    input: &ModulePlacementInput<'_>,
    documents: &[&crate::IndexedFile],
    (contains, names): (&dyn Fn(&str) -> bool, &FolderNames<'_>),
    (selected, sources): (&BTreeSet<rift_core::ProjectPath>, RequestedSources),
    files_max: usize,
) -> Result<BTreeSet<rift_core::ProjectPath>, rift_error::RiftError> {
    let mut requested = rust::module_source_paths(
        input,
        documents,
        (contains, names),
        (selected, sources),
        files_max,
    )?;
    requested.extend(
        typescript::changed_metadata_paths(input, selected)
            .into_iter()
            .filter(|path| contains(path.as_str())),
    );
    for metadata in input.files().iter().chain(input.context_sources()) {
        // A local Python project places a listed module only beside every other one it lists.
        let places_modules =
            input.namespace().is_local() && python::is_project_manifest(metadata.path());
        if !places_modules && !selected.contains(metadata.path()) {
            continue;
        }
        if let Some(paths) = build_paths(*metadata, input.files(), input.syntax()) {
            for path in paths {
                if contains(&path.0) {
                    requested.insert(rift_core::ProjectPath::new(path.0)?);
                }
            }
        }
    }
    if requested.len() > files_max {
        return rift_error::errors::analysis::package_input_too_many_files()
            .field("package_files_max")
            .bound(files_max)
            .observed(requested.len())
            .fail();
    }
    Ok(requested)
}

pub(crate) use rust::configuration::{
    Admission as RustAdmission, Configuration as RustConfiguration,
    Configurations as RustConfigurations, Requirements as RustRequirements,
};
pub(crate) use rust::file_scope as rust_file_scope;
pub(crate) use rust::{
    CargoManifests, CargoTarget, CargoTargets, ManifestChanges, cargo_targets,
    chain_modules as rust_chain_modules,
};
