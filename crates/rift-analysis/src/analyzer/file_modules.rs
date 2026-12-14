//! Physical declarations of complete package ECMAScript modules.

use rift_syntax::EcmaScriptExtension;
use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{SourceKind, SourceUnitId as CoreSourceUnitId};

use crate::{Edge, WorkspaceSemantics};
use rift_error::RiftError;
use rift_protocol::{
    identity::{SymbolAddress, SymbolNamespace},
    index::{PACKAGE_SOURCE_BYTES_MAX, PackageAnalysisWarning, PackageSourceUnit, PackageSymbol},
    read::{Digest, EdgeKind, SymbolKind, TextRange},
};
use rift_provider::AssembledSymbol;

use super::{
    AnalyzedFile, ExactPackageInput, ExactPackageLimits, Records, bound, digest_of,
    file_module_declarations_retained, javascript_module_source,
    module::typescript::JavaScriptModulePaths, truncation, wire_path, wire_unit,
};

impl Records {
    pub(super) fn retain_selected_ecmascript_facts(
        &mut self,
        input: &ExactPackageInput<'_>,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
    ) -> Result<(), RiftError> {
        let owner = input.namespace();
        let limits = input.limits();
        let namespace = input.module_placement_input();
        let authored = super::module::typescript::checked_javascript_module_paths(&namespace);
        let supplemental =
            self.retain_ecmascript_modules(owner, analyzed, semantics, limits, &authored)?;
        self.retain_javascript_documented_types(analyzed, semantics, limits.edges_max());
        self.retain_javascript_callback_argument_properties(owner, analyzed, limits)?;
        if matches!(owner, SymbolNamespace::Package { manager, .. } if manager == "npm") {
            let candidates = self.checked_local_export_module_candidates(analyzed, semantics);
            self.retain_file_module_candidates(owner, &candidates, limits.declarations_max())?;
            self.retain_incomplete_local_export_references(semantics, limits.edges_max());
        }
        self.retain_checked_declaration_specifiers(owner, analyzed, semantics, limits)?;
        self.retain_imported_export_selectors(semantics, limits.edges_max());
        self.retain_checked_inline_import_type_edges(semantics, limits.edges_max());
        self.retain_commonjs_argument_imports(semantics, limits.edges_max());
        self.retain_checked_inline_import_modules(semantics, limits.edges_max());
        let checked_callback_modules =
            if super::module::typescript::checked_commonjs_package(&namespace) {
                self.retain_checked_commonjs_modules(owner, analyzed, semantics, limits)?
            } else {
                BTreeSet::new()
            };
        self.retain_written_callback_argument_properties(owner, analyzed, limits)?;
        if !checked_callback_modules.is_empty() {
            self.retain_ecmascript_callback_edges_in(
                owner,
                analyzed,
                semantics,
                limits,
                EdgeKind::Reads,
                Some(&checked_callback_modules),
            )?;
        }
        self.retain_quoted_callback_argument_properties(owner, analyzed, limits)?;
        self.retain_module_callback_name_reads(
            owner,
            analyzed,
            semantics,
            limits,
            &checked_callback_modules,
        )?;
        self.retain_ecmascript_callback_bindings(owner, analyzed, limits)?;
        self.retain_supplemental_ecmascript_modules(
            owner,
            analyzed,
            semantics,
            limits,
            &supplemental,
        )
    }

    /// Reads only the selected units' module adjacency; declaration edges are already retained.
    fn retain_javascript_documented_types(
        &mut self,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limit: usize,
    ) {
        let objects = self
            .objects
            .iter()
            .filter_map(|row| row.fqdn.as_ref())
            .collect::<BTreeSet<_>>();
        let references = analyzed
            .iter()
            .filter(|file| {
                rift_syntax::EcmaScriptLanguage::parse(&file.file.syntax().language().name)
                    == Some(rift_syntax::EcmaScriptLanguage::JavaScript)
            })
            .filter_map(|file| Some((file, semantics.edges().edge_module(file.placement.unit())?)))
            .filter(|(_, module)| objects.contains(module))
            .flat_map(|(file, module)| {
                semantics
                    .edges()
                    .outgoing(module)
                    .iter()
                    .filter(move |edge| {
                        edge.kind() == EdgeKind::HasType
                            && edge.occurrence().unit() == file.placement.unit()
                    })
            })
            .collect::<Vec<_>>();
        let mut written = self
            .edges
            .iter()
            .map(documented_type_edge_key)
            .collect::<BTreeSet<_>>();
        for edge in references {
            let row = edge.to_protocol();
            if !written.insert(documented_type_edge_key(&row)) {
                continue;
            }
            if self.edges.len() >= limit {
                self.warn(truncation(
                    "edges",
                    u64::try_from(limit).unwrap_or(u64::MAX),
                ));
                return;
            }
            self.edges.push(row);
        }
    }

    fn retain_supplemental_ecmascript_modules(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
        modules: &FileModuleCandidates<'_>,
    ) -> Result<(), RiftError> {
        if modules.is_empty() || self.symbols_truncated {
            return Ok(());
        }
        let first = self.declarations.len();
        self.retain_file_module_candidates(owner, modules, limits.declarations_max())?;
        let admitted = self.declarations[first..]
            .iter()
            .map(|declaration| declaration.symbol.as_str().to_owned())
            .collect::<BTreeSet<_>>();
        if admitted.is_empty() {
            return Ok(());
        }
        let store = semantics.edges();
        let new_endpoint = |edge: &&Edge| {
            store
                .edge_module(edge.occurrence().unit())
                .is_some_and(|module| admitted.contains(module.as_str()))
                || admitted.contains(edge.to().as_str())
        };
        self.retain_file_module_edge_rows(
            ecmascript_file_module_edges(semantics, &[EdgeKind::Imports, EdgeKind::Reads], false)
                .filter(new_endpoint),
            limits.edges_max(),
        );
        self.retain_ecmascript_callback_edges_in(
            owner,
            analyzed,
            semantics,
            limits,
            EdgeKind::Calls,
            Some(&admitted),
        )?;
        self.retain_file_module_edge_rows(
            ecmascript_file_module_edges(semantics, &[EdgeKind::References], false)
                .chain(ecmascript_file_module_edges(
                    semantics,
                    &[EdgeKind::Imports],
                    true,
                ))
                .filter(new_endpoint),
            limits.edges_max(),
        );
        Ok(())
    }

    fn retain_checked_commonjs_modules(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
    ) -> Result<BTreeSet<String>, RiftError> {
        if self.symbols_truncated {
            return Ok(BTreeSet::new());
        }
        let candidates = commonjs_expression_entries(owner, analyzed, &self.units);
        if candidates.values().any(Option::is_some) {
            self.retain_file_module_candidates(owner, &candidates, limits.declarations_max())?;
        }
        let targets = self.complete_require_targets();
        if !targets.values().any(Option::is_some) {
            return Ok(BTreeSet::new());
        }
        let (loaders, loads) =
            checked_relative_require_sources(owner, analyzed, &self.units, semantics, &targets);
        let before = self.declarations.len();
        self.retain_file_module_candidates(owner, &loaders, limits.declarations_max())?;
        let admitted = self.declarations[before..]
            .iter()
            .filter(|row| row.source_complete)
            .map(|row| row.symbol.as_str().to_owned())
            .collect::<BTreeSet<_>>();
        let written = self
            .edges
            .iter()
            .filter(|edge| {
                edge.kinds == [EdgeKind::Imports]
                    && (admitted.contains(edge.from.as_str())
                        || admitted.contains(edge.to.as_str()))
            })
            .filter_map(|edge| {
                let site = edge.occurrence.as_ref()?;
                Some((
                    edge.from.as_str(),
                    edge.to.as_str(),
                    site.range.start,
                    site.range.end,
                ))
            })
            .collect::<BTreeSet<_>>();
        let loads = loads
            .into_iter()
            .filter_map(|load| {
                let edge = load.edge;
                let new_source = admitted.contains(edge.from().as_str());
                let new_target = admitted.contains(edge.to().as_str());
                let checked = (new_source && (load.target_complete || new_target))
                    || (new_target && load.source_complete);
                let range = edge.occurrence().range();
                (checked
                    && !written.contains(&(
                        edge.from().as_str(),
                        edge.to().as_str(),
                        range.start(),
                        range.end(),
                    )))
                .then_some(edge)
            })
            .collect::<Vec<_>>();
        self.retain_file_module_edge_rows(loads.into_iter(), limits.edges_max());
        if !admitted.is_empty() {
            self.retain_ecmascript_callback_edges(
                owner,
                analyzed,
                semantics,
                limits,
                EdgeKind::Calls,
            )?;
            let store = semantics.edges();
            self.retain_file_module_edge_rows(
                store.edges().filter(|edge| {
                    edge.kind() == EdgeKind::Reads
                        && edge.is_file_module_reference()
                        && store
                            .edge_module(edge.occurrence().unit())
                            .is_some_and(|module| admitted.contains(module.as_str()))
                }),
                limits.edges_max(),
            );
        }
        self.retain_javascript_callback_argument_properties(owner, analyzed, limits)?;
        Ok(admitted)
    }

    fn complete_require_targets(&self) -> BTreeMap<String, Option<String>> {
        let modules = self
            .objects
            .iter()
            .filter(|object| object.kinds.contains(&SymbolKind::Module))
            .filter_map(|object| object.fqdn.as_ref())
            .collect::<BTreeSet<_>>();
        let units = self
            .units
            .iter()
            .filter(|unit| unit.source_complete)
            .map(|unit| (unit.unit.as_str(), unit.source.as_str()))
            .collect::<BTreeMap<_, _>>();
        let mut targets = BTreeMap::new();
        for row in self
            .declarations
            .iter()
            .filter(|row| modules.contains(&row.symbol))
        {
            let complete = row.source_complete
                && row.range.start == 0
                && units.get(row.unit.as_str()).copied() == Some(row.source.as_str());
            targets
                .entry(row.symbol.as_str().to_owned())
                .and_modify(|previous| *previous = None)
                .or_insert_with(|| complete.then(|| row.unit.as_str().to_owned()));
        }
        targets
    }

    pub(super) fn retain_ecmascript_modules<'file>(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &'file [AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
        authored: &JavaScriptModulePaths<'_>,
    ) -> Result<FileModuleCandidates<'file>, RiftError> {
        if matches!(owner, SymbolNamespace::Package { manager, .. } if manager == "npm") {
            let supplemental = self.retain_ecmascript_file_modules(
                owner,
                analyzed,
                semantics,
                limits.declarations_max(),
                authored,
            )?;
            self.retain_ecmascript_file_module_edges(
                semantics,
                limits.edges_max(),
                &[EdgeKind::Imports, EdgeKind::Reads],
                false,
            );
            self.retain_ecmascript_callback_edges(
                owner,
                analyzed,
                semantics,
                limits,
                EdgeKind::Calls,
            )?;
            self.retain_ecmascript_file_module_edges(
                semantics,
                limits.edges_max(),
                &[EdgeKind::References],
                false,
            );
            self.retain_ecmascript_callback_edges(
                owner,
                analyzed,
                semantics,
                limits,
                EdgeKind::Reads,
            )?;
            self.retain_ecmascript_file_module_edges(
                semantics,
                limits.edges_max(),
                &[EdgeKind::Imports],
                true,
            );
            return Ok(supplemental);
        }
        Ok(BTreeMap::new())
    }

    pub(super) fn retain_checked_declaration_specifiers(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
    ) -> Result<(), RiftError> {
        if !matches!(owner, SymbolNamespace::Package { manager, .. } if manager == "npm") {
            return Ok(());
        }
        let candidates = self.checked_declaration_source_candidates(analyzed);
        let before = self.declarations.len();
        self.retain_file_module_candidates(owner, &candidates, limits.declarations_max())?;
        let new_modules = self.declarations[before..]
            .iter()
            .map(|row| row.symbol.as_str().to_owned())
            .collect::<BTreeSet<_>>();
        if !new_modules.is_empty() {
            let references = semantics.edges().edges().filter(|edge| {
                edge.kind() == EdgeKind::Imports
                    && edge.is_written_module_specifier()
                    && (new_modules.contains(edge.from().as_str())
                        || new_modules.contains(edge.to().as_str()))
            });
            self.retain_file_module_edge_rows(references, limits.edges_max());
        }
        Ok(())
    }

    pub(super) fn retain_imported_export_selectors(
        &mut self,
        semantics: &WorkspaceSemantics,
        edge_limit: usize,
    ) {
        let references = semantics
            .edges()
            .edges()
            .filter(|edge| edge.is_imported_export_selector());
        self.retain_file_module_edge_rows(references, edge_limit);
    }

    pub(super) fn retain_checked_inline_import_type_edges(
        &mut self,
        semantics: &WorkspaceSemantics,
        limit: usize,
    ) {
        let mut references = semantics
            .edges()
            .edges()
            .filter(|edge| edge.is_inline_import_type_reference())
            .peekable();
        if references.peek().is_none() {
            return;
        }
        let complete = self
            .units
            .iter()
            .filter(|unit| unit.source_complete)
            .map(|unit| unit.unit.as_str())
            .collect::<BTreeSet<_>>();
        let declarations = self
            .declarations
            .iter()
            .map(|row| (row.symbol.as_str(), row.unit.as_str()))
            .collect::<BTreeSet<_>>();
        let types = self
            .objects
            .iter()
            .filter(|row| row.kinds.contains(&SymbolKind::Type))
            .filter_map(|row| row.fqdn.as_ref())
            .map(SymbolAddress::as_str)
            .collect::<BTreeSet<_>>();
        for edge in references {
            let from = edge.from().as_str();
            let unit = edge.occurrence().unit().to_string();
            if !complete.contains(unit.as_str())
                || !declarations.contains(&(from, unit.as_str()))
                || !types.contains(edge.to().as_str())
            {
                continue;
            }
            if self.edges.len() >= limit {
                self.warn(truncation(
                    "edges",
                    u64::try_from(limit).unwrap_or(u64::MAX),
                ));
                return;
            }
            self.edges.push(edge.to_protocol());
        }
    }

    pub(super) fn retain_checked_inline_import_modules(
        &mut self,
        semantics: &WorkspaceSemantics,
        limit: usize,
    ) {
        let mut references = semantics
            .edges()
            .edges()
            .filter(|edge| edge.is_inline_import_module())
            .peekable();
        if references.peek().is_none() {
            return;
        }
        let units = self
            .units
            .iter()
            .filter(|unit| unit.source_complete)
            .map(|unit| (unit.unit.as_str(), unit.source.as_str()))
            .collect::<BTreeMap<_, _>>();
        let modules = self
            .objects
            .iter()
            .filter(|object| object.kinds.contains(&SymbolKind::Module))
            .filter_map(|object| object.fqdn.as_ref())
            .collect::<BTreeSet<_>>();
        let mut complete = BTreeMap::new();
        for row in &self.declarations {
            if modules.contains(&row.symbol)
                && row.source_complete
                && row.range.start == 0
                && units.get(row.unit.as_str()) == Some(&row.source.as_str())
            {
                complete
                    .entry(row.symbol.as_str())
                    .and_modify(|prior| *prior = None)
                    .or_insert(Some(row.unit.as_str()));
            }
        }
        for edge in references {
            let unit = edge.occurrence().unit().to_string();
            if complete.get(edge.from().as_str()).copied().flatten() != Some(unit.as_str())
                || complete
                    .get(edge.to().as_str())
                    .copied()
                    .flatten()
                    .is_none()
            {
                continue;
            }
            if self.edges.len() >= limit {
                self.warn(truncation(
                    "edges",
                    u64::try_from(limit).unwrap_or(u64::MAX),
                ));
                return;
            }
            self.edges.push(edge.to_protocol());
        }
    }

    pub(super) fn retain_commonjs_argument_imports(
        &mut self,
        semantics: &WorkspaceSemantics,
        edge_limit: usize,
    ) {
        let references = semantics
            .edges()
            .edges()
            .filter(|edge| edge.is_commonjs_argument_import());
        self.retain_file_module_edge_rows(references, edge_limit);
    }

    fn checked_declaration_source_candidates<'file>(
        &self,
        analyzed: &'file [AnalyzedFile],
    ) -> FileModuleCandidates<'file> {
        let complete = self
            .units
            .iter()
            .filter(|unit| unit.source_complete)
            .map(|unit| unit.unit.as_str())
            .collect::<BTreeSet<_>>();
        let mut modules = FileModuleCandidates::new();
        for file in analyzed {
            let Some(module) = file.placement.logical_identity(".") else {
                continue;
            };
            let syntax = file.file.syntax();
            let proven = ShippedLanguage::of(syntax.language())
                .is_some_and(ShippedLanguage::is_typescript)
                && crate::static_resolution::is_declaration_file(file.file.path().as_str())
                && !file.file.source().is_empty()
                && !syntax.has_errors()
                && syntax.left_out_declaration_count() == 0
                && complete.contains(file.placement.unit().to_string().as_str())
                && syntax
                    .static_facts()
                    .is_some_and(rift_syntax::StaticFacts::has_javascript_module_statement);
            modules
                .entry(module)
                .and_modify(|candidate| *candidate = None)
                .or_insert_with(|| proven.then_some((file, false)));
        }
        modules
    }

    fn checked_local_export_module_candidates<'file>(
        &self,
        analyzed: &'file [AnalyzedFile],
        semantics: &WorkspaceSemantics,
    ) -> FileModuleCandidates<'file> {
        let edges = semantics.edges();
        let mut selectors = edges
            .edges()
            .filter(|edge| edge.is_incomplete_local_export_reference())
            .peekable();
        if selectors.peek().is_none() {
            return BTreeMap::new();
        }
        let declared = self
            .declarations
            .iter()
            .map(|row| (row.symbol.as_str(), row.unit.as_str()))
            .collect::<BTreeSet<_>>();
        let sources = selectors
            .filter_map(|edge| {
                let unit = edge.occurrence().unit();
                declared
                    .contains(&(edge.to().as_str(), unit.to_string().as_str()))
                    .then_some((edge.from(), unit))
            })
            .collect::<BTreeSet<_>>();
        let complete = self
            .units
            .iter()
            .filter(|unit| unit.source_complete)
            .map(|unit| unit.unit.as_str())
            .collect::<BTreeSet<_>>();
        let mut modules = FileModuleCandidates::new();
        for file in analyzed {
            let Some(module) = file.placement.logical_identity(".") else {
                continue;
            };
            let unit = file.placement.unit();
            let proven = sources.contains(&(module, unit))
                && complete.contains(unit.to_string().as_str())
                && file.file.syntax().left_out_declaration_count() == 0;
            modules
                .entry(module)
                .and_modify(|candidate| *candidate = None)
                .or_insert_with(|| proven.then_some((file, false)));
        }
        modules
    }

    pub(super) fn retain_incomplete_local_export_references(
        &mut self,
        semantics: &WorkspaceSemantics,
        edge_limit: usize,
    ) {
        let references = semantics
            .edges()
            .edges()
            .filter(|edge| edge.is_incomplete_local_export_reference());
        self.retain_file_module_edge_rows(references, edge_limit);
    }

    /// Adds references with a retained authored module and target.
    fn retain_ecmascript_file_module_edges(
        &mut self,
        semantics: &WorkspaceSemantics,
        edge_limit: usize,
        kinds: &[EdgeKind],
        deferred_exports: bool,
    ) {
        self.retain_file_module_edge_rows(
            ecmascript_file_module_edges(semantics, kinds, deferred_exports),
            edge_limit,
        );
    }

    fn retain_file_module_edge_rows<'a>(
        &mut self,
        references: impl Iterator<Item = &'a Edge>,
        edge_limit: usize,
    ) {
        let mut references = references.peekable();
        let Some(first) = references.peek() else {
            return;
        };
        let complete_units = first.is_incomplete_local_export_reference().then(|| {
            self.units
                .iter()
                .filter(|unit| unit.source_complete)
                .map(|unit| unit.unit.as_str())
                .collect::<BTreeSet<_>>()
        });
        let local_targets = complete_units.as_ref().map(|_| {
            self.declarations
                .iter()
                .map(|row| (row.symbol.as_str(), row.unit.as_str()))
                .collect::<BTreeSet<_>>()
        });
        let modules = self
            .objects
            .iter()
            .filter(|object| object.kinds.contains(&SymbolKind::Module))
            .filter_map(|object| object.fqdn.as_ref())
            .collect::<BTreeSet<_>>();
        let declared = self
            .declarations
            .iter()
            .filter(|declaration| modules.contains(&declaration.symbol))
            .map(|declaration| (declaration.symbol.as_str(), declaration.unit.as_str()))
            .collect::<BTreeMap<_, _>>();
        if declared.is_empty() {
            return;
        }
        let source_units = declared.values().copied().collect::<BTreeSet<_>>();
        let objects = self
            .objects
            .iter()
            .filter_map(|object| object.fqdn.as_ref())
            .map(SymbolAddress::as_str)
            .collect::<BTreeSet<_>>();
        for edge in references {
            let unit = edge.occurrence().unit().to_string();
            let from = edge.from().as_str();
            let to = edge.to().as_str();
            if complete_units
                .as_ref()
                .is_some_and(|units| !units.contains(unit.as_str()))
                || local_targets
                    .as_ref()
                    .is_some_and(|targets| !targets.contains(&(to, unit.as_str())))
            {
                continue;
            }
            let retained = if edge.kind() == EdgeKind::References {
                declared.get(from).copied() == Some(unit.as_str()) && objects.contains(to)
            } else {
                let source_matches = if edge.is_commonjs_argument_import() {
                    declared.get(from).copied() == Some(unit.as_str())
                } else {
                    source_units.contains(unit.as_str())
                };
                source_matches && objects.contains(from) && declared.contains_key(to)
            };
            if !retained {
                continue;
            }
            if self.edges.len() >= edge_limit {
                self.warn(truncation(
                    "edges",
                    u64::try_from(edge_limit).unwrap_or(u64::MAX),
                ));
                return;
            }
            self.edges.push(edge.to_protocol());
        }
    }

    /// Admits whole-file declarations after the earlier publication rows.
    fn retain_ecmascript_file_modules<'file>(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &'file [AnalyzedFile],
        semantics: &WorkspaceSemantics,
        declaration_limit: usize,
        authored: &JavaScriptModulePaths<'_>,
    ) -> Result<FileModuleCandidates<'file>, RiftError> {
        if self.symbols_truncated {
            return Ok(BTreeMap::new());
        }
        let (modules, supplemental) =
            file_module_candidates(owner, analyzed, &self.units, semantics, authored);
        self.retain_file_module_candidates(owner, &modules, declaration_limit)?;
        Ok(supplemental)
    }

    fn retain_file_module_candidates(
        &mut self,
        owner: &SymbolNamespace,
        modules: &FileModuleCandidates<'_>,
        declaration_limit: usize,
    ) -> Result<(), RiftError> {
        if self.symbols_truncated {
            return Ok(());
        }
        let declared = self
            .declarations
            .iter()
            .map(|row| row.symbol.clone())
            .collect::<BTreeSet<_>>();
        let objects = self
            .objects
            .iter()
            .enumerate()
            .filter_map(|(position, row)| Some((row.fqdn.as_ref()?.as_str().to_owned(), position)))
            .collect::<BTreeMap<_, _>>();
        let declaration_limit = declaration_limit.min(bound(self.publication.symbols));
        let checked = modules
            .iter()
            .filter_map(|(&module, &file)| Some((module, file?)));
        let modules = checked
            .clone()
            .filter(|(_, (_, existing))| *existing)
            .chain(checked.filter(|(_, (_, existing))| !*existing));
        for (module, (file, _)) in modules {
            if !module.path().declarations().is_empty() {
                continue;
            }
            let name = module.path().specifier();
            let language = file.file.syntax().language();
            if !super::unit_has_owner(file.placement.unit(), owner)
                || module.language().name != language.name
                || declared.contains(module)
            {
                continue;
            }
            let position = objects.get(module.as_str()).copied();
            if position.is_some_and(|position| {
                let object = &self.objects[position];
                object.origin.source_kind != SourceKind::Synthetic
                    || !object.kinds.contains(&SymbolKind::Module)
            }) {
                continue;
            }
            if self.declarations.len() >= declaration_limit {
                self.symbols_truncated = true;
                self.warn(truncation(
                    "declarations",
                    u64::try_from(declaration_limit).unwrap_or(u64::MAX),
                ));
                return Ok(());
            }
            let source = file.file.source();
            let path = wire_path(file.file.path());
            let bytes = u64::try_from(source.len()).unwrap_or(u64::MAX);
            if !self.retained_source_fits(bytes) {
                self.warn(PackageAnalysisWarning::SourceTruncated {
                    path,
                    dropped: bytes,
                });
                continue;
            }
            let position = if let Some(position) = position {
                position
            } else {
                let position = self.objects.len();
                if !self.publish_file_module(owner, language, &name, module) {
                    return Ok(());
                }
                position
            };
            let retained = self.retained(source, &path, 1)?;
            let origin = AssembledSymbol::wire_origin(file.placement.origin());
            self.objects[position].origin = origin.clone();
            let mut declaration = PackageSymbol {
                symbol: module.clone(),
                origin,
                unit: wire_unit(file.placement.unit()),
                range: TextRange {
                    start: 0,
                    end: bytes,
                },
                syntax_element_kind: None,
                line: 1,
                signature_indices: Vec::new(),
                type_indices: Vec::new(),
                documentation_indices: Vec::new(),
                source: retained.text,
                source_complete: retained.complete,
                public: file.reached,
                digest: Digest(String::new()),
            };
            declaration.digest = digest_of(&declaration, owner)?;
            self.declarations.push(declaration);
        }
        Ok(())
    }

    pub(super) fn retained_source_fits(&self, bytes: u64) -> bool {
        self.retained_source
            .map_or(bytes <= u64::from(PACKAGE_SOURCE_BYTES_MAX), |limit| {
                bytes <= u64::from(limit.record_bytes_max)
                    && bytes
                        <= limit
                            .total_bytes_max
                            .saturating_sub(self.retained_source_bytes)
            })
    }
}

type FileModuleCandidates<'file> =
    BTreeMap<&'file SymbolAddress, Option<(&'file AnalyzedFile, bool)>>;

fn commonjs_expression_entries<'file>(
    owner: &SymbolNamespace,
    analyzed: &'file [AnalyzedFile],
    units: &[PackageSourceUnit],
) -> FileModuleCandidates<'file> {
    let SymbolNamespace::Package { manager, name, .. } = owner else {
        return BTreeMap::new();
    };
    if manager != "npm" {
        return BTreeMap::new();
    }
    let complete = units
        .iter()
        .filter(|unit| unit.source_complete)
        .map(|unit| unit.unit.as_str())
        .collect::<BTreeSet<_>>();
    let mut candidates = BTreeMap::<_, Option<(&AnalyzedFile, bool)>>::new();
    for file in analyzed {
        let Some(module) = file.placement.logical_identity(".") else {
            continue;
        };
        let syntax = file.file.syntax();
        let path = file.file.path().as_str();
        let proven = ShippedLanguage::of(syntax.language()) == Some(ShippedLanguage::JavaScript)
            && !path.contains('/')
            && path.ends_with(EcmaScriptExtension::Js.as_str())
            && syntax.declaration_syntax_complete()
            && complete.contains(file.placement.unit().to_string().as_str())
            && super::unit_has_owner(file.placement.unit(), owner)
            && module.path().declarations().is_empty()
            && module.path().specifier() == *name
            && syntax.static_facts().is_some_and(|facts| {
                facts.has_commonjs_expression_export() && !facts.has_javascript_module_syntax()
            });
        candidates
            .entry(module)
            .and_modify(|candidate| *candidate = None)
            .or_insert(proven.then_some((file, false)));
    }
    candidates
}

struct CheckedRelativeRequire<'edge> {
    edge: &'edge Edge,
    source_complete: bool,
    target_complete: bool,
}

/// Admits a complete secondary script through its checked load of a retained module.
fn checked_relative_require_sources<'file, 'edge>(
    owner: &SymbolNamespace,
    analyzed: &'file [AnalyzedFile],
    units: &[PackageSourceUnit],
    semantics: &'edge WorkspaceSemantics,
    entries: &BTreeMap<String, Option<String>>,
) -> (
    FileModuleCandidates<'file>,
    Vec<CheckedRelativeRequire<'edge>>,
) {
    let SymbolNamespace::Package { name, .. } = owner else {
        return (BTreeMap::new(), Vec::new());
    };
    let complete = units
        .iter()
        .filter(|unit| unit.source_complete)
        .map(|unit| unit.unit.as_str())
        .collect::<BTreeSet<_>>();
    let mut checked = BTreeMap::new();
    for file in analyzed {
        let Some(module) = file.placement.logical_identity(".") else {
            continue;
        };
        let unit = file.placement.unit();
        let path = file.file.path().as_str();
        let syntax = file.file.syntax();
        let physical = unit.to_string();
        let existing = entries.get(module.as_str());
        let source_complete =
            existing.is_some_and(|surface| surface.as_deref() == Some(physical.as_str()));
        let complete_source = ShippedLanguage::of(syntax.language())
            == Some(ShippedLanguage::JavaScript)
            && path.ends_with(EcmaScriptExtension::Js.as_str())
            && syntax.declaration_syntax_complete()
            && (existing.is_none() || source_complete)
            && complete.contains(physical.as_str())
            && super::unit_has_owner(file.placement.unit(), owner)
            && module.path().declarations().is_empty()
            && module.path().specifier() == format!("{name}/{path}");
        let mut loads = BTreeMap::<_, Option<&Edge>>::new();
        if complete_source {
            let ranges = written_relative_require_ranges(file);
            for load in semantics.edges().outgoing(module) {
                let site = load.occurrence();
                let range = (site.range().start(), site.range().end());
                if load.kind() == EdgeKind::Imports
                    && load.is_file_module_reference()
                    && !load.is_commonjs_argument_import()
                    && site.unit() == unit
                    && load.to() != module
                    && ranges.contains(&range)
                {
                    loads
                        .entry(range)
                        .and_modify(|edge| *edge = None)
                        .or_insert(Some(load));
                }
            }
        }
        let loads = loads
            .into_values()
            .flatten()
            .map(|edge| CheckedRelativeRequire {
                edge,
                source_complete,
                target_complete: entries.get(edge.to().as_str()).is_some_and(Option::is_some),
            })
            .collect::<Vec<_>>();
        let admit = existing.is_none() && loads.iter().any(|load| load.target_complete);
        checked
            .entry(module)
            .and_modify(|candidate| *candidate = None)
            .or_insert_with(|| (!loads.is_empty()).then_some((admit, file, loads)));
    }
    let mut candidates = BTreeMap::new();
    let mut loads = Vec::new();
    for (module, checked) in checked {
        if let Some((admit, file, edges)) = checked {
            if admit {
                candidates.insert(module, Some((file, false)));
            }
            loads.extend(edges);
        }
    }
    (candidates, loads)
}

fn written_relative_require_ranges(file: &AnalyzedFile) -> BTreeSet<(u64, u64)> {
    let source = file.file.source();
    let leading = source.len() - source.trim_start().len();
    let trailing = source.trim_end().len()..=source.len();
    file.file
        .syntax()
        .static_facts()
        .into_iter()
        .flat_map(rift_syntax::StaticFacts::bindings)
        .filter_map(|binding| {
            let rift_syntax::StaticBindingKind::JavaScriptRequire { module, .. } = binding.kind
            else {
                return None;
            };
            let start = usize::try_from(binding.scope.start).ok()?;
            let end = usize::try_from(binding.scope.end).ok()?;
            let literal = source
                .get(usize::try_from(module.start).ok()?..usize::try_from(module.end).ok()?)?;
            (start <= leading
                && trailing.contains(&end)
                && (literal.starts_with("./")
                    || literal.starts_with("../")
                    || matches!(literal, "." | "..")))
            .then_some(())?;
            Some((module.start.checked_sub(1)?, module.end.checked_add(1)?))
        })
        .collect()
}

fn file_module_candidates<'file>(
    owner: &SymbolNamespace,
    analyzed: &'file [AnalyzedFile],
    units: &[PackageSourceUnit],
    semantics: &WorkspaceSemantics,
    authored: &JavaScriptModulePaths<'_>,
) -> (FileModuleCandidates<'file>, FileModuleCandidates<'file>) {
    let proven_receivers = commonjs_module_source_units(semantics);
    let callback_sources =
        super::javascript_callbacks::typescript_callback_module_sources(analyzed, semantics);
    let complete = units
        .iter()
        .filter(|unit| unit.source_complete)
        .map(|unit| unit.unit.as_str())
        .collect::<BTreeSet<_>>();
    let mut modules = BTreeMap::new();
    for file in analyzed {
        let syntax = file.file.syntax();
        let language = ShippedLanguage::of(syntax.language());
        let path = file.file.path().as_str();
        let Some(module) = file.placement.logical_identity(".") else {
            continue;
        };
        let explicit = matches!(
            (
                language,
                path.rfind('.')
                    .and_then(|dot| EcmaScriptExtension::parse(&path[dot..]))
            ),
            (
                Some(ShippedLanguage::JavaScript),
                Some(EcmaScriptExtension::Mjs | EcmaScriptExtension::Cjs)
            ) | (
                Some(ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx),
                Some(EcmaScriptExtension::Mts | EcmaScriptExtension::Cts)
            )
        );
        let previous = explicit || javascript_module_source(owner, file);
        let written = language.is_some_and(ShippedLanguage::is_ecmascript)
            && syntax.primary_symbols_len() > 0
            && (previous || proven_receivers.contains(file.placement.unit()));
        let authored_module = !file.file.source().is_empty()
            && match language {
                Some(ShippedLanguage::JavaScript) => authored.scopes.contains(path),
                Some(ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx) => {
                    !crate::static_resolution::is_declaration_file(path)
                        && syntax.static_facts().is_some_and(|facts| {
                            facts.has_javascript_module_statement() && !facts.reexports().is_empty()
                        })
                        || callback_sources.direct.contains(file.placement.unit())
                }
                _ => false,
            };
        let supplemental = !file.file.source().is_empty()
            && match language {
                Some(ShippedLanguage::JavaScript) => authored.routes.contains(path),
                Some(ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx) => {
                    callback_sources
                        .static_members
                        .contains(file.placement.unit())
                }
                _ => false,
            };
        let proven = (written || authored_module || supplemental)
            && !syntax.has_errors()
            && file_module_declarations_retained(file)
            && complete.contains(file.placement.unit().to_string().as_str());
        modules
            .entry(module)
            .and_modify(|file| *file = None)
            .or_insert(proven.then_some((file, written || authored_module, previous)));
    }
    let mut established = BTreeMap::new();
    let mut supplemental = BTreeMap::new();
    for (id, candidate) in modules {
        match candidate {
            Some((file, true, previous)) => established.insert(id, Some((file, previous))),
            Some((file, false, _)) => supplemental.insert(id, Some((file, false))),
            None => continue,
        };
    }
    (established, supplemental)
}

fn ecmascript_file_module_edges<'graph>(
    semantics: &'graph WorkspaceSemantics,
    kinds: &'graph [EdgeKind],
    deferred_exports: bool,
) -> impl Iterator<Item = &'graph Edge> {
    kinds.iter().copied().flat_map(move |kind| {
        semantics.edges().edges().filter(move |edge| {
            edge.is_file_module_reference()
                && !edge.is_incomplete_local_export_reference()
                && !edge.is_imported_export_selector()
                && !edge.is_commonjs_argument_import()
                && !edge.is_inline_import_module()
                && edge.kind() == kind
                && edge.is_deferred_commonjs_export_import() == deferred_exports
        })
    })
}

fn commonjs_module_source_units(semantics: &WorkspaceSemantics) -> BTreeSet<&CoreSourceUnitId> {
    let edges = semantics.edges();
    edges
        .edges()
        .filter(|edge| {
            edge.is_file_module_reference()
                && edge.kind() == EdgeKind::Reads
                && edges.edge_module(edge.occurrence().unit()) == Some(edge.to())
        })
        .map(|edge| edge.occurrence().unit())
        .collect()
}

/// The identity used when retaining a documentation type edge already read by a provider.
fn documented_type_edge_key(
    row: &rift_protocol::index::StoredEdge,
) -> (
    SymbolAddress,
    SymbolAddress,
    rift_protocol::read::ExactKind,
    Option<rift_protocol::read::SourceUnitSpan>,
) {
    (
        row.from.clone(),
        row.to.clone(),
        row.kind.clone(),
        row.occurrence.clone(),
    )
}

#[cfg(test)]
mod documented_type_tests {
    use super::*;
    use rift_protocol::read::{EdgeDerivation, EdgeProvider};

    #[test]
    fn documented_type_retention_joins_provider_rows() {
        let analysis = super::super::fixture::package_result_with_metadata(
            ShippedLanguage::JavaScript,
            vec![("index.js", "/** @type {import('x').T} */\nexports.value = function() {};\n")],
            None,
            Some(("package.json", r#"{"name":"beacon","version":"1.0.0","main":"index.js","type":"commonjs","dependencies":{"x":"1.0.0"}}"#)),
        ).expect("JavaScript package");
        let (publication, files, semantics, _) = analysis.into_parts();
        let candidates = files
            .iter()
            .filter_map(|file| semantics.edges().edge_module(file.placement.unit()))
            .flat_map(|module| {
                semantics
                    .edges()
                    .outgoing(module)
                    .iter()
                    .filter(|edge| edge.kind() == EdgeKind::HasType)
            })
            .collect::<Vec<_>>();
        assert_eq!(candidates.len(), 1);
        let expected = candidates[0].to_protocol();
        let mut provider_row = expected.clone();
        provider_row.provider = EdgeProvider::Lsp;
        provider_row.derivation = EdgeDerivation::Heuristic;
        provider_row.confidence = Some(0.5);
        let mut records = Records {
            objects: publication.objects,
            ..Records::default()
        };
        records.retain_javascript_documented_types(&files, &semantics, 2);
        assert_eq!(records.edges.as_slice(), std::slice::from_ref(&expected));
        records.edges[0] = provider_row.clone();
        records.retain_javascript_documented_types(&files, &semantics, 2);
        assert_eq!(records.edges, [provider_row]);
        assert_eq!(
            documented_type_edge_key(&records.edges[0]),
            documented_type_edge_key(&expected)
        );
    }

    #[test]
    fn documented_type_edge_identity_joins_provider_metadata() {
        let first: rift_protocol::index::StoredEdge = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/javascript/main.js",
            "to": "rift://symbol/javascript/x#Foo",
            "kind": "has_type", "kinds": ["has_type"],
            "occurrence": {"unit": "rift://source?namespace=local&path=main.js", "range": {"start": 10, "end": 13}},
            "provider": "static", "derivation": "resolution"
        })).expect("type edge");
        let mut second = first.clone();
        second.provider = EdgeProvider::Lsp;
        second.derivation = EdgeDerivation::Heuristic;
        second.confidence = Some(0.5);
        assert_eq!(
            documented_type_edge_key(&first),
            documented_type_edge_key(&second)
        );
        let mut written = BTreeSet::from([documented_type_edge_key(&first)]);
        written.insert(documented_type_edge_key(&second));
        assert_eq!(written.len(), 1);
        second.occurrence.as_mut().expect("site").range.start += 1;
        written.insert(documented_type_edge_key(&second));
        second.to = first.from.clone();
        written.insert(documented_type_edge_key(&second));
        second.from = first.to.clone();
        written.insert(documented_type_edge_key(&second));
        second.kind = rift_protocol::read::ExactKind("reads".to_owned());
        written.insert(documented_type_edge_key(&second));
        assert_eq!(written.len(), 5);
    }
}
