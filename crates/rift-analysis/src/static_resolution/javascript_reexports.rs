//! Admits ECMAScript re-export declarations before graph normalization.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptWellKnownName;
use rift_syntax::{EcmaScriptKeyword, EcmaScriptSymbolKind};
pub(super) mod directory;

use directory::{Directory, Row};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use rift_core::{ProjectPath, ReferenceRole};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_syntax::{DocumentPlacement, StaticBindingKind, SyntaxExportBinding, SyntaxExportKind};

use super::javascript::{
    ModuleMode, PackageModes, builtin_commonjs_name, javascript_or_typescript, js_binding,
};
use super::javascript_exports::{Exports, NameIndex, ResolvedExport, literal_contents};
use super::manifest_files::ManifestFiles;
use super::{File, StaticSource, Target, Work, admitted_facts};
use crate::ModulePlacementInput;
use crate::analyzer::module::typescript::{binding_name_from_token, commonjs, scope_prefix};
use crate::analyzer::module::{ExportBinding, PreparedModule, SelectedFile, TypeScriptModuleCache};

/// The name an ECMAScript module gives its default export and a `CommonJS` module value.
const DEFAULT_NAME: &str = EcmaScriptKeyword::Default.as_str();

pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    prepared: &mut PreparedModule,
    selected: &[SelectedFile<'_>],
    placements: &[&DocumentPlacement],
    captured: Option<super::ReexportCapture<'_>>,
) {
    if !selected
        .iter()
        .any(|file| javascript_or_typescript(file.syntax.language()))
    {
        return;
    }
    let Some(mut documents) = sources(selected, placements, captured) else {
        prepared.unresolved_exports = true;
        return;
    };
    if captured.is_some() {
        documents.retain(|document| javascript_or_typescript(document.facts.language()));
    }
    let unresolved = prepared.unresolved_exports;
    if !prepare_directory(input, prepared, &documents, captured) {
        // An unchanged, successful file should have its recorded charge. If that
        // invariant fails, restart the same bounded pass without any receipts.
        prepared.unresolved_exports = unresolved;
        let _ = prepare_directory(input, prepared, &documents, None);
    }
}

fn prepare_directory(
    input: &ModulePlacementInput<'_>,
    prepared: &mut PreparedModule,
    documents: &[StaticSource<'_>],
    captured: Option<super::ReexportCapture<'_>>,
) -> bool {
    let mut work = Work::new();
    let files = rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.javascript_reexport_files",
        {
            match captured {
                Some(capture) => super::preparation::PreparedFiles::ecmascript(
                    documents,
                    &mut work,
                    capture.previous,
                    |document| {
                        capture
                            .namespace?
                            .reexport_work(document.path, document.replay_facts?)
                    },
                )
                .map(Directory::captured),
                None => files(documents, &mut work).map(Directory::eager),
            }
        }
    );
    let Some(files) = files else {
        prepared.unresolved_exports = true;
        return true;
    };
    let modes = rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.javascript_package_modes",
        {
            // The manifests are read again only when one of them changed.
            let previous = captured.and_then(|capture| capture.previous);
            let manifests = previous.and_then(|previous| {
                let held = previous.manifest_files()?;
                ManifestFiles::captured(input, Some(held))
            });
            PackageModes::new(
                input,
                &BTreeMap::new(),
                &mut work,
                previous,
                manifests.as_ref(),
            )
        }
    );
    let names = NameIndex::default();
    let resolver = Exports {
        files: &files,
        modes: &modes,
        names: Some(&names),
    };
    let mut additions = Vec::new();
    rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.javascript_reexport_lookup",
        {
            files.visit(|row| {
                work.charge();
                match row {
                    Row::Ready(file) => {
                        collect(&resolver, file, prepared, &mut additions, &mut work);
                    }
                    Row::Deferred(file) => {
                        commonjs_source(&resolver, file.document, file.facts, &mut work);
                        charge_local_bindings(file.document, &mut work);
                    }
                }
                Some(())
            });
        }
    );
    if !files.complete() {
        return false;
    }
    let namespace = captured.and_then(|capture| capture.namespace);
    append_unclaimed(prepared, additions, namespace);
    collect_commonjs_modules(input, &resolver, prepared, &mut work);
    let refused =
        crate::analyzer::module::typescript::conflicting_export_identities(&prepared.exports);
    prepared.unresolved_exports |= !refused.is_empty();
    prepared
        .exports
        .retain(|export| !refused.contains(export.identity.as_str()));
    true
}

#[cfg(test)]
thread_local! {
    /// The files whose names were compared with those of the aliases.
    pub(crate) static CLAIMS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[rift_tracing::timed("analysis.javascript_reexport_claims", component = "analysis")]
fn append_unclaimed(
    prepared: &mut PreparedModule,
    mut additions: Vec<ExportBinding>,
    namespace: Option<&TypeScriptModuleCache>,
) {
    // A declaration of any file, as in an ambient module, keeps its identity.
    if !additions.is_empty() {
        let candidates = additions
            .iter()
            .map(|alias| &alias.identity)
            .collect::<BTreeSet<_>>();
        let scopes = candidates
            .iter()
            .filter_map(|identity| scope_prefix(identity))
            .collect::<HashSet<_>>();
        // Equal identities have one scope. So a file holds no alias while all its names are
        // of a scope no alias has.
        let can_hold = |path: &str, anchors| {
            namespace
                .and_then(|namespace| namespace.scope_of(path, anchors))
                .is_none_or(|scope| scopes.contains(scope))
        };
        let held = prepared
            .anchors
            .iter()
            .filter(|(path, anchors)| can_hold(path.as_str(), *anchors))
            .flat_map(|(_, anchors)| {
                #[cfg(test)]
                CLAIMS_READ.set(CLAIMS_READ.get() + 1);
                anchors.values()
            })
            .filter(|identity| candidates.contains(*identity))
            .collect::<BTreeSet<_>>();
        let placed = additions.len();
        additions.retain(|alias: &ExportBinding| !held.contains(&alias.identity));
        prepared.unresolved_exports |= additions.len() < placed;
        prepared.exports.extend(additions);
    }
}

fn sources<'source>(
    selected: &[SelectedFile<'source>],
    placements: &[&'source DocumentPlacement],
    captured: Option<super::ReexportCapture<'source>>,
) -> Option<Vec<StaticSource<'source>>> {
    selected
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let document = captured
                .and_then(|capture| capture.documents.get(index))
                .filter(|document| {
                    document.path() == file.path
                        && std::ptr::eq(document.syntax(), file.syntax)
                        && std::ptr::eq(document.source(), file.source)
                });
            Some(StaticSource {
                path: file.path,
                source: file.source,
                facts: file.syntax,
                captured: None,
                replay_facts: document.map(|doc| doc.syntax_facts()),
                replay_content: document.map(|doc| doc.source_content()),
                replay_placement: None,
                placement: *placements.get(index)?,
                capture_identity: None,
                identity: file.identity.clone(),
            })
        })
        .collect()
}

struct CommonJsModules<'input> {
    package_name: &'input str,
    physical_paths: BTreeSet<&'input ProjectPath>,
    module_owners: BTreeMap<SymbolAddress, Option<String>>,
    alias_ids: BTreeSet<SymbolAddress>,
}

impl CommonJsModules<'_> {
    fn collect_forward<'source>(
        &mut self,
        input: &ModulePlacementInput<'_>,
        resolver: &Exports<'_, 'source>,
        file: &File<'source>,
        binding: &SyntaxExportBinding,
        prepared: &mut PreparedModule,
        work: &mut Work,
    ) {
        let Some((exported, module)) = commonjs_forward(resolver, file, binding, work) else {
            return;
        };
        let Some(identity) = export_identity(file, exported, prepared)
            .filter(|identity| !self.alias_ids.contains(identity))
        else {
            prepared.unresolved_exports = true;
            return;
        };
        let Some(path) = commonjs::relative_target(file.document.path, module, |path| {
            self.physical_paths.contains(path)
        }) else {
            return;
        };
        let Some(imported) = resolver
            .imported(file, module, work)
            .filter(|imported| imported.document.path == &path)
            .filter(|imported| commonjs_file(resolver, imported, work))
        else {
            return;
        };
        let Some(target) = commonjs_value(resolver, imported, false, work) else {
            return;
        };
        let label = format!("{}/{path}", self.package_name);
        let Some(module_identity) = identity_for(
            input.namespace(),
            imported.document.facts.language(),
            &rift_protocol::identity::SymbolPath::module_specifier(&label, Vec::new()),
        ) else {
            return;
        };
        if self
            .module_owners
            .get(&module_identity)
            .is_some_and(|owner| owner.as_deref() != Some(path.as_str()))
        {
            prepared.unresolved_exports = true;
            return;
        }
        let selected = SelectedFile {
            path: imported.document.path,
            source: imported.document.source,
            syntax: imported.document.facts,
            identity: imported.document.identity.clone(),
        };
        let already_placed = prepared.anchors.get(path.as_str()).is_some_and(|anchors| {
            anchors.get(".") == Some(&module_identity)
                && anchors.contains_key(&target.symbol.qualified_name)
        });
        if !already_placed
            && !commonjs::admit_file(
                input,
                &selected,
                &label,
                Some(&target.symbol.qualified_name),
                prepared,
            )
        {
            prepared.unresolved_exports = true;
            return;
        }
        let declaration = ResolvedExport::Declaration {
            target,
            member: None,
        };
        if let Some(export) =
            placed_target(file, binding, exported, identity, declaration, prepared)
        {
            self.module_owners
                .insert(module_identity, Some(path.as_str().to_owned()));
            self.alias_ids.insert(export.identity.clone());
            prepared.exports.push(export);
        }
    }
}

#[rift_tracing::timed("analysis.commonjs_modules", component = "analysis")]
fn collect_commonjs_modules(
    input: &ModulePlacementInput<'_>,
    resolver: &Exports<'_, '_>,
    prepared: &mut PreparedModule,
    work: &mut Work,
) {
    let SymbolNamespace::Package { name, manager, .. } = input.namespace() else {
        return;
    };
    if manager != "npm" || prepared.commonjs_modules.is_empty() {
        return;
    }
    let mut physical_paths = BTreeSet::new();
    for source in input.files().iter().chain(input.context_sources()) {
        work.charge();
        physical_paths.insert(source.path());
    }
    let root_files = std::mem::take(&mut prepared.commonjs_modules);
    let mut module_owners = BTreeMap::<SymbolAddress, Option<String>>::new();
    for (path, anchors) in &prepared.anchors {
        work.charge();
        if let Some(identity) = anchors.get(".") {
            module_owners
                .entry(identity.clone())
                .and_modify(|owner| *owner = None)
                .or_insert_with(|| Some(path.clone()));
        }
    }
    let mut alias_ids = BTreeSet::new();
    for export in &prepared.exports {
        work.charge();
        alias_ids.insert(export.identity.clone());
    }
    let mut modules = CommonJsModules {
        package_name: name,
        physical_paths,
        module_owners,
        alias_ids,
    };
    for source_path in root_files {
        work.charge();
        let Some(file) = resolver.files.get(source_path.as_str()) else {
            continue;
        };
        if !commonjs_file(resolver, file, work)
            || commonjs_value(resolver, file, true, work).is_none()
        {
            continue;
        }
        let Some(source) = module_id(file.document, prepared) else {
            continue;
        };
        if modules
            .module_owners
            .get(&source)
            .and_then(Option::as_deref)
            != Some(source_path.as_str())
        {
            continue;
        }
        for binding in file.document.facts.export_bindings().unwrap_or_default() {
            work.charge();
            modules.collect_forward(input, resolver, file, binding, prepared, work);
        }
    }
}

fn commonjs_file<'source>(
    resolver: &Exports<'_, 'source>,
    file: &File<'source>,
    work: &mut Work,
) -> bool {
    commonjs_source(resolver, file.document, file.facts, work)
}

fn commonjs_source(
    resolver: &Exports<'_, '_>,
    document: &StaticSource<'_>,
    facts: &rift_syntax::StaticFacts,
    work: &mut Work,
) -> bool {
    ShippedLanguage::of(document.facts.language()) == Some(ShippedLanguage::JavaScript)
        && !facts.has_javascript_module_syntax()
        && resolver.modes.mode(document.path.as_str(), work) == ModuleMode::CommonJs
}

fn commonjs_value<'source>(
    resolver: &Exports<'_, 'source>,
    file: &File<'source>,
    synchronized: bool,
    work: &mut Work,
) -> Option<Target<'source>> {
    let witness = file.facts.commonjs_export()?;
    if witness.synchronized != synchronized {
        return None;
    }
    // Bindings are sorted by their assignment range. The witness points to the complete write.
    let bindings = file.document.facts.export_bindings()?;
    let index = bindings.partition_point(|binding| binding.range < witness.assignment);
    let export = bindings.get(index)?;
    if export.range != witness.assignment
        || export.kind != SyntaxExportKind::Default
        || !file.javascript_export_is_stable(export)
    {
        return None;
    }
    let local = export.local?;
    let name = file.text(local)?;
    let binding = js_binding(
        file,
        resolver.modes,
        name,
        local.start,
        ReferenceRole::Read,
        work,
    )?;
    if binding.kind != StaticBindingKind::Local
        || witness.initialized.binary_search(&binding.name).is_err()
        || file.javascript_binding_reassigned(binding)
    {
        return None;
    }
    let target = file.target_at(binding.name)?;
    let kind = if synchronized {
        EcmaScriptSymbolKind::Function
    } else {
        EcmaScriptSymbolKind::Variable
    }
    .as_str();
    if target.symbol.kind != kind
        || target.symbol.container.is_some()
        || (synchronized && target.symbol.body_range.is_none())
    {
        return None;
    }
    if synchronized {
        // A reference outside the wrapper could freeze or replace the function's export names.
        for reference in file.facts.references() {
            if reference.target != local && file.text(reference.target)? == name {
                return None;
            }
        }
    }
    Some(target)
}

fn commonjs_forward<'source>(
    resolver: &Exports<'_, 'source>,
    file: &File<'source>,
    export: &SyntaxExportBinding,
    work: &mut Work,
) -> Option<(&'source str, &'source str)> {
    if export.kind != SyntaxExportKind::Named
        || export.source.is_some()
        || export.container.is_some()
        || file.declares_its_export(export)
        || !file.javascript_export_is_stable(export)
    {
        return None;
    }
    let local = export.local?;
    let exported = file.text(export.exported?)?;
    if matches!(
        EcmaScriptWellKnownName::parse(exported),
        Some(
            EcmaScriptWellKnownName::Proto
                | EcmaScriptWellKnownName::Prototype
                | EcmaScriptWellKnownName::Name
                | EcmaScriptWellKnownName::Length
                | EcmaScriptWellKnownName::Arguments
                | EcmaScriptWellKnownName::Caller
        )
    ) {
        return None;
    }
    let binding = js_binding(
        file,
        resolver.modes,
        file.text(local)?,
        local.start,
        ReferenceRole::Read,
        work,
    )?;
    let StaticBindingKind::JavaScriptRequire {
        require,
        module,
        export: None,
    } = binding.kind
    else {
        return None;
    };
    (file
        .facts
        .commonjs_export()?
        .initialized
        .binary_search(&binding.name)
        .is_ok()
        && !file.javascript_binding_reassigned(binding)
        && builtin_commonjs_name(
            file,
            resolver.modes,
            EcmaScriptWellKnownName::Require.as_str(),
            require.start,
            work,
        ))
    .then_some((exported, file.text(module)?))
}

fn files<'source>(
    documents: &'source [StaticSource<'source>],
    work: &mut Work,
) -> Option<super::replay::Files<'source>> {
    let mut files = BTreeMap::new();
    for document in documents
        .iter()
        .filter(|document| javascript_or_typescript(document.facts.language()))
    {
        work.charge();
        let Some(facts) = admitted_facts(document) else {
            continue;
        };
        files.insert(
            document.path.as_str(),
            File::new(document, facts, None, &|_| false, work)?,
        );
    }
    Some(super::replay::Files(std::sync::Arc::new(files)))
}

fn collect<'source>(
    resolver: &Exports<'_, 'source>,
    file: &File<'source>,
    prepared: &mut PreparedModule,
    additions: &mut Vec<ExportBinding>,
    work: &mut Work,
) {
    let forwarding = Forwarding {
        resolver,
        file,
        commonjs: commonjs_file(resolver, file, work),
    };
    let mut previous = None;
    for binding in file.document.facts.export_bindings().unwrap_or_default() {
        let next = additions.len();
        // Two modules of one condition can be the same file.
        let first = match previous {
            Some((range, first)) if forwarding.commonjs && range == binding.range => first,
            _ => next,
        };
        previous = Some((binding.range, first));
        let names = forwarding.names(binding, work).unwrap_or_default();
        // Different spellings can give one star occurrence the same name and target.
        let mut star_targets = (!forwarding.commonjs
            && binding.kind == SyntaxExportKind::All
            && names.len() > 1
            && names.iter().any(|name| name.starts_with(['"', '\''])))
        .then(BTreeSet::new);
        for name in names {
            work.charge();
            let Some(target) = forwarding
                .target(binding, name, work)
                .and_then(|target| forwarding.place(binding, name, target, prepared))
            else {
                continue;
            };
            if additions[first..next]
                .iter()
                .all(|alias| alias.identity != target.identity)
                && star_targets.as_mut().is_none_or(|seen| {
                    seen.insert((
                        target.identity.clone(),
                        target.target.clone(),
                        target.target_path.clone(),
                        target.target_range,
                    ))
                })
            {
                additions.push(target);
            }
        }
    }
}

/// These bindings return from `Forwarding::names` before looking up another file.
pub(super) fn local_bindings(file: &File<'_>) -> bool {
    file.document
        .facts
        .export_bindings()
        .unwrap_or_default()
        .iter()
        .all(|binding| binding.source.is_none() && local_binding(file, binding))
}

fn local_binding(file: &File<'_>, binding: &SyntaxExportBinding) -> bool {
    binding.container.is_some()
        || binding
            .local
            .is_none_or(|local| file.target_at(local).is_some())
}

fn charge_local_bindings(document: &StaticSource<'_>, work: &mut Work) {
    for _ in document.facts.export_bindings().unwrap_or_default() {
        work.charge();
    }
}

/// What the export bindings of one file give to names of other files.
struct Forwarding<'resolver, 'index, 'source> {
    resolver: &'resolver Exports<'index, 'source>,
    file: &'resolver File<'source>,
    commonjs: bool,
}

impl<'source> Forwarding<'_, '_, 'source> {
    fn place(
        &self,
        binding: &SyntaxExportBinding,
        name: &str,
        resolved: ResolvedExport<'_>,
        prepared: &mut PreparedModule,
    ) -> Option<ExportBinding> {
        // The resolver already matched the written selectors. Decode the published name
        // when the existing decoder and the identity contract accept it.
        let decoded = (!self.commonjs && name.starts_with(['"', '\'']))
            .then(|| binding_name_from_token(name))
            .flatten()
            .filter(|value| rift_core::is_portable_name(value));
        let name = decoded.as_deref().unwrap_or(name);
        if !self.commonjs && binding.kind == SyntaxExportKind::All && name == DEFAULT_NAME {
            return None;
        }
        if !self.commonjs && binding.source.is_some() && binding.kind != SyntaxExportKind::All {
            release_unexported(self.file, name, prepared);
        }
        let identity = export_identity(self.file, name, prepared)?;
        placed_target(self.file, binding, name, identity, resolved, prepared)
    }

    /// The module a binding writes, by the contents of its specifier.
    fn module(&self, binding: &SyntaxExportBinding) -> Option<&'source str> {
        literal_contents(self.file.text(binding.source?)?)
    }

    /// The names a binding can give to declarations of other files.
    fn names(&self, binding: &SyntaxExportBinding, work: &mut Work) -> Option<Vec<&'source str>> {
        work.charge();
        let Self {
            resolver,
            file,
            commonjs,
        } = *self;
        if let Some(module) = self.module(binding) {
            if binding.kind == SyntaxExportKind::All {
                let imported = resolver.imported_module(file, module, work)?;
                let names = resolver.names(imported, None, work)?;
                let default = commonjs.then_some(DEFAULT_NAME);
                return Some(names.written.iter().copied().chain(default).collect());
            }
        } else if binding.source.is_some() || commonjs || local_binding(file, binding) {
            return None;
        }
        let name = match binding.kind {
            SyntaxExportKind::Default => DEFAULT_NAME,
            _ => file.text(binding.exported?)?,
        };
        Some(vec![name])
    }

    /// What one of those names reaches.
    fn target(
        &self,
        binding: &SyntaxExportBinding,
        name: &'source str,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        let Self {
            resolver,
            file,
            commonjs,
        } = *self;
        if commonjs {
            return self
                .required(binding, name, work)
                .filter(|target| target.key().0 != file.document.path);
        }
        let Some(module) = self.module(binding) else {
            // `import { name } from` with `export { name }` gives what `export { name } from`
            // gives.
            return own_export(resolver, file, name, work)
                .filter(|target| target.key().0 != file.document.path);
        };
        let (imported, local) = match binding.kind {
            SyntaxExportKind::Namespace => {
                let imported = resolver.imported_module(file, module, work)?;
                return Some(ResolvedExport::Module(imported.document));
            }
            SyntaxExportKind::All => (resolver.imported_module(file, module, work)?, name),
            SyntaxExportKind::Named | SyntaxExportKind::Default => {
                let local = file.text(binding.local?)?;
                (
                    resolver.imported_for(file, module, local, ModuleMode::Esm, work)?,
                    local,
                )
            }
        };
        let value = own_export(resolver, imported, local, work)?;
        if binding.kind == SyntaxExportKind::All
            && own_export(resolver, file, name, work)?.key() != value.key()
        {
            return None;
        }
        Some(value)
    }

    /// What a `CommonJS` file gives a name through a module it requires.
    fn required(
        &self,
        binding: &SyntaxExportBinding,
        name: &'source str,
        work: &mut Work,
    ) -> Option<ResolvedExport<'source>> {
        let Self { resolver, file, .. } = *self;
        let target = if name == DEFAULT_NAME {
            resolver.resolve_value(file, ReferenceRole::Call, work)
        } else {
            resolver.resolve_file(file, name, ModuleMode::CommonJs, ReferenceRole::Call, work)
        };
        let member = || {
            // A member of an object literal is no export of its own.
            resolver
                .literal_member(file, (name != DEFAULT_NAME).then_some(name), work)
                .map(|target| ResolvedExport::Declaration {
                    target,
                    member: None,
                })
        };
        target
            .or_else(member)
            .filter(|target| matches!(target, ResolvedExport::Declaration { .. }))
            .filter(|_| binding.kind != SyntaxExportKind::Named)
    }
}

/// What the file gives a name, as a type before a value.
fn own_export<'source>(
    resolver: &Exports<'_, 'source>,
    file: &File<'source>,
    name: &'source str,
    work: &mut Work,
) -> Option<ResolvedExport<'source>> {
    resolver
        .resolve_file(file, name, ModuleMode::Esm, ReferenceRole::Type, work)
        .or_else(|| resolver.resolve_file(file, name, ModuleMode::Esm, ReferenceRole::Read, work))
}

fn module_id(file: &StaticSource<'_>, prepared: &PreparedModule) -> Option<SymbolAddress> {
    prepared.anchors.get(file.path.as_str())?.get(".").cloned()
}

fn export_identity(
    file: &File<'_>,
    name: &str,
    prepared: &PreparedModule,
) -> Option<SymbolAddress> {
    if !rift_core::is_portable_name(name) {
        return None;
    }
    let source = module_id(file.document, prepared)?;
    let identity = source
        .with_path(&source.path().child(name.to_owned()))
        .ok()?;
    if prepared
        .anchors
        .get(file.document.path.as_str())?
        .values()
        .any(|own| *own == identity)
    {
        return None;
    }
    Some(identity)
}

/// `export .. from` binds no local name: a same-named top-level declaration that the file
/// does not export is another symbol. It takes the spelling of a separate local group,
/// `name#ordinal`, so that the exported name keeps the identity of the export.
fn release_unexported(file: &File<'_>, name: &str, prepared: &mut PreparedModule) {
    let path = file.document.path.as_str();
    if prepared
        .scoped_anchors
        .get(path)
        .is_some_and(|scoped| scoped.contains_key(name))
    {
        return;
    }
    let Some(original) = prepared
        .anchors
        .get(path)
        .and_then(|anchors| anchors.get(name))
        .cloned()
    else {
        return;
    };
    let Some(exported) = module_id(file.document, prepared)
        .and_then(|module| module.with_path(&module.path().child(name.to_owned())).ok())
    else {
        return;
    };
    if original != exported {
        return;
    }
    let declarations = file
        .document
        .facts
        .symbols()
        .iter()
        .filter(|symbol| symbol.qualified_name == name)
        .collect::<Vec<_>>();
    let exported_locally = file
        .document
        .facts
        .export_bindings()
        .unwrap_or_default()
        .iter()
        .any(|binding| {
            binding.source.is_none()
                && binding
                    .local
                    .is_some_and(|local| file.text(local) == Some(name))
        });
    let Some(ordinal) = declarations
        .iter()
        .map(|symbol| symbol.declaration_ordinal)
        .min()
        .filter(|_| {
            !exported_locally && declarations.iter().all(|symbol| symbol.container.is_none())
        })
    else {
        return;
    };
    let base = original.path();
    let prefix = base.declarations().to_vec();
    let Some(last) = prefix.last() else {
        return;
    };
    let mut renamed_prefix = prefix.clone();
    if let Some(leaf) = renamed_prefix.last_mut() {
        *leaf = format!("{last}#{ordinal}");
    }
    let Ok(renamed) = original.with_path(&base.with_declarations(renamed_prefix.clone())) else {
        return;
    };
    let occupied = prepared
        .anchors
        .values()
        .flat_map(|anchors| anchors.values())
        .any(|identity| *identity == renamed)
        || prepared
            .scoped_anchors
            .values()
            .flat_map(|groups| groups.values())
            .flat_map(|group| group.values())
            .any(|identity| *identity == renamed)
        || prepared
            .exports
            .iter()
            .any(|export| export.identity == renamed);
    if occupied {
        return;
    }
    let Some(anchors) = prepared.anchors.get_mut(path) else {
        return;
    };
    for identity in std::sync::Arc::make_mut(anchors).values_mut() {
        let current = identity.path();
        if current.module() != base.module() || !current.declarations().starts_with(&prefix) {
            continue;
        }
        let mut moved_path = renamed_prefix.clone();
        moved_path.extend_from_slice(&current.declarations()[prefix.len()..]);
        if let Ok(moved) = identity.with_path(&current.with_declarations(moved_path)) {
            *identity = moved;
        }
    }
}

fn identity_for(
    owner: &SymbolNamespace,
    language: &rift_protocol::read::Language,
    path: &rift_protocol::identity::SymbolPath,
) -> Option<SymbolAddress> {
    crate::PackageAnalyzer::symbol_address(&(owner.clone()), language, path).ok()
}

fn placed_target(
    file: &File<'_>,
    binding: &SyntaxExportBinding,
    name: &str,
    identity: SymbolAddress,
    resolved: ResolvedExport<'_>,
    prepared: &PreparedModule,
) -> Option<ExportBinding> {
    let (target_file, target, target_qualified_name, target_range) = match resolved {
        ResolvedExport::Declaration {
            target,
            member: None,
        } => (
            target.file,
            prepared
                .anchors
                .get(target.file.path.as_str())?
                .get(&target.symbol.qualified_name)?
                .clone(),
            target.symbol.qualified_name.clone(),
            Some(target.symbol.item_range),
        ),
        ResolvedExport::Module(target) => {
            (target, module_id(target, prepared)?, ".".to_owned(), None)
        }
        ResolvedExport::Declaration { .. } => return None,
    };
    Some(ExportBinding {
        target_owner: match target_file.placement.unit().resolver().as_str() {
            "project" => SymbolNamespace::Local,
            _ => target_file.placement.unit().source_owner()?.clone(),
        },
        path: file.document.path.as_str().to_owned(),
        binding: binding.clone(),
        identity,
        target,
        target_path: target_file.path.as_str().to_owned(),
        target_ordinal: 0,
        target_qualified_name,
        target_range,
        name: name.to_owned(),
        qualified_name: name.to_owned(),
    })
}

#[cfg(test)]
mod preparation_tests {
    use super::super::javascript_exports::ExportFiles as _;
    use super::*;
    use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

    fn check_local_binding_charges(local: &File<'_>) {
        let bindings = local
            .document
            .facts
            .export_bindings()
            .expect("export bindings");
        assert!(!bindings.is_empty() && local_bindings(local));
        let namespace = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            local.document.facts.language(),
            &[],
            &[],
            &[],
            crate::ExactPackageLimits::new(32, 32_768),
        )
        .expect("test namespace");
        let modes = PackageModes::new(&namespace, &BTreeMap::new(), &mut Work::new(), None, None);
        let files = super::super::replay::Files::default();
        let resolver = Exports {
            files: &files,
            modes: &modes,
            names: None,
        };
        {
            let mut actual = Work::new();
            commonjs_source(&resolver, local.document, local.facts, &mut actual);
            charge_local_bindings(local.document, &mut actual);
            let mut expected = Work::new();
            let mut prepared = PreparedModule::default();
            let mut additions = Vec::new();
            collect(
                &resolver,
                local,
                &mut prepared,
                &mut additions,
                &mut expected,
            );
            assert!(additions.is_empty() && !prepared.unresolved_exports);
            assert_eq!(actual.used, expected.used);
        }
    }

    /// TypeScript facts parsed from `text` under the identity key of its bytes.
    fn typescript(path: &ProjectPath, text: &str) -> std::sync::Arc<rift_syntax::SyntaxFacts> {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(module_path!(), "::typescript").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let source = SyntaxSource {
            path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        registry::provider_for_extension("ts")
            .expect("TypeScript")
            .analyze(source, SyntaxLimits::default())
            .expect("source syntax")
            .into_facts()
    }

    #[test]
    fn captured_reexport_tables_keep_sequential_work_and_all_files() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::captured_reexport_tables_keep_sequential_work_and_all_files"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let texts = [
            "export function a() { return 1; }",
            "export { a } from './a';",
            "function f(x) { return x; }",
            "import { a } from './a'; export { a };",
        ];
        let paths = ["a.ts", "b.ts", "c.ts", "d.ts"]
            .map(|path| ProjectPath::new(path).expect("source path"));
        let placements = paths
            .each_ref()
            .map(|path| DocumentPlacement::project_path(path).expect("placement"));
        let parsed: [_; 4] = std::array::from_fn(|index| typescript(&paths[index], texts[index]));
        let docs: [_; 4] = std::array::from_fn(|index| StaticSource {
            path: &paths[index],
            source: texts[index],
            facts: &parsed[index],
            captured: None,
            replay_facts: Some(&parsed[index]),
            replay_content: None,
            replay_placement: None,
            placement: &placements[index],
            capture_identity: None,
            identity: fixture_file_key_1.clone(),
        });
        let receipts = paths.each_ref().map(|_| std::sync::OnceLock::new());
        let receipt_for = |doc: &StaticSource<'_>| {
            paths
                .iter()
                .position(|path| path == doc.path)
                .map(|index| &receipts[index])
        };
        let recorded = super::super::preparation::PreparedFiles::ecmascript(
            &docs,
            &mut Work::new(),
            None,
            receipt_for,
        )
        .expect("initial work");
        assert!(recorded.deferred.is_empty());
        let held = receipts.each_ref().map(|receipt| receipt.get().is_some());
        assert_eq!(held, [true, false, true, false]);
        check_local_binding_charges(&recorded.files["a.ts"]);
        let mut full = Work::new();
        let ordinary = files(&docs, &mut full).expect("complete sequential re-export preparation");
        assert_eq!(ordinary.0.len(), 4);
        {
            let mut sequential = Work::new();
            let baseline = files(&docs, &mut sequential);
            let mut captured = Work::new();
            let result = super::super::preparation::PreparedFiles::ecmascript(
                &docs,
                &mut captured,
                None,
                receipt_for,
            );
            assert_eq!(baseline.is_some(), result.is_some(), "captured preparation");
            assert_eq!(sequential.used, captured.used, "captured preparation");
            if let (Some(expected), Some(result)) = (baseline, result) {
                assert_eq!(
                    result.deferred.keys().copied().collect::<Vec<_>>(),
                    ["a.ts", "c.ts"]
                );
                let directory = Directory::captured(result);
                let mut paths = Vec::new();
                directory.visit(|row| {
                    paths.push(match row {
                        Row::Ready(file) => file.document.path.as_str(),
                        Row::Deferred(file) => file.document.path.as_str(),
                    });
                    Some(())
                });
                assert_eq!(paths, expected.0.keys().copied().collect::<Vec<_>>());
                assert_eq!(
                    directory
                        .get("c.ts")
                        .expect("deferred lookup")
                        .document
                        .source,
                    texts[2]
                );
                assert!(directory.complete());
            }
        }
    }
}
