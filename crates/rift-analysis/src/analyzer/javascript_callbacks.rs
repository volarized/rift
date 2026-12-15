//! Physical caller ownership for directly passed anonymous ECMAScript functions.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{PortableSymbolFacts, ReferenceRole, SourceUnitId as CoreSourceUnitId};
use rift_error::RiftError;
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::index::{PackageAnalysisWarning, PackageSymbol, StoredEdge};
use rift_protocol::read::{
    Digest, EdgeKind, EdgeProvider, ExactKind, SourceKind, SymbolKind, TextRange,
};
use rift_provider::{AssembledSymbol, NormalizedTarget};
use rift_syntax::{
    ByteRange, StaticBindingKind, StaticCallee, StaticFunctionContext, SyntaxProvider,
    SyntaxSource, TypeScriptDialect,
};

use crate::{EnclosingDefinitions, ExactPackageLimits, StaticUse, WorkspaceSemantics};

use super::{
    AnalyzedFile, Records, bound, digest_of, line_of, line_starts, truncation, wire_path, wire_unit,
};

mod argument_properties;
mod lexical_bindings;

/// One written function value and its ordinal among the unit's function expressions.
#[derive(Clone, Copy)]
struct Callback {
    range: ByteRange,
    ordinal: usize,
    kind: &'static str,
}

struct CallbackFile<'file> {
    file: &'file AnalyzedFile,
    module: &'file SymbolFqdn,
    unit: rift_protocol::read::SourceUnitId,
    lines: Vec<usize>,
    scopes: EnclosingDefinitions<Option<Callback>>,
    member_receivers: BTreeMap<ByteRange, ByteRange>,
}

struct CallbackEdge<'call, 'file> {
    site: (&'call SymbolFqdn, &'call StaticUse<'call>),
    file: &'call CallbackFile<'file>,
    caller: Callback,
    existing: Option<usize>,
}

type CallbackEdgeKey<'site> = (&'site str, u64, u64, &'site str, &'site str);

impl Records {
    /// Uses already resolved targets, and corrects admitted sites before adding any more edges.
    pub(super) fn retain_ecmascript_callback_edges(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
        kind: EdgeKind,
    ) -> Result<(), RiftError> {
        self.retain_ecmascript_callback_edges_in(owner, analyzed, semantics, limits, kind, None)
    }

    pub(super) fn retain_ecmascript_callback_edges_in(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
        kind: EdgeKind,
        modules: Option<&BTreeSet<String>>,
    ) -> Result<(), RiftError> {
        self.retain_callback_edges(
            owner,
            analyzed,
            semantics,
            limits,
            kind,
            modules,
            CallbackReads::Members,
        )
    }

    /// Plain name reads in a module-level callback body, which no function owns. They run after
    /// written argument properties, so those properties place their callback first. Checked
    /// `CommonJS` modules keep only the reads their own checked pass accepted.
    pub(super) fn retain_module_callback_name_reads(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
        checked: &BTreeSet<String>,
    ) -> Result<(), RiftError> {
        self.retain_callback_edges(
            owner,
            analyzed,
            semantics,
            limits,
            EdgeKind::Reads,
            None,
            CallbackReads::ModuleNames(checked),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn retain_callback_edges(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        semantics: &WorkspaceSemantics,
        limits: ExactPackageLimits,
        kind: EdgeKind,
        modules: Option<&BTreeSet<String>>,
        reads: CallbackReads<'_>,
    ) -> Result<(), RiftError> {
        if self.symbols_truncated {
            return Ok(());
        }
        let mut files = self.ecmascript_callback_files(analyzed, kind);
        if let Some(modules) = modules {
            files.retain(|_, file| modules.contains(file.module.as_str()));
        }
        if let CallbackReads::ModuleNames(checked) = reads {
            files.retain(|_, file| !checked.contains(file.module.as_str()));
        }
        if files.is_empty() {
            return Ok(());
        }
        let objects = self
            .objects
            .iter()
            .filter_map(|object| object.fqdn.clone())
            .collect::<BTreeSet<_>>();
        let uses = super::file_modules::owned_uses(semantics).collect::<Vec<_>>();
        let mut edges = checked_callback_edges(&files, &uses, &objects, kind);
        if kind == EdgeKind::Reads {
            if modules.is_some() {
                self.retain_checked_callback_local_reads(&mut edges);
            } else {
                match reads {
                    CallbackReads::Members => retain_checked_member_reads(&mut edges),
                    CallbackReads::ModuleNames(_) => {
                        let modules = files
                            .values()
                            .map(|file| file.module.as_str())
                            .collect::<BTreeSet<_>>();
                        let published = self
                            .edges
                            .iter()
                            .filter_map(|edge| stored_callback_edge_key(edge, kind))
                            .filter(|&(_, _, _, from, _)| !modules.contains(from))
                            .map(|(unit, start, end, _, to)| (unit, start, end, to))
                            .collect::<BTreeSet<_>>();
                        retain_module_name_reads(&mut edges);
                        edges.retain(|&(unit, start, end, _, to), _| {
                            !published.contains(&(unit, start, end, to))
                        });
                    }
                }
            }
        }
        for (index, edge) in self.edges.iter().enumerate() {
            if let Some(key) = stored_callback_edge_key(edge, kind)
                && let Some(candidate) = edges.get_mut(&key)
            {
                candidate.existing = Some(index);
            }
        }
        let mut callers = BTreeMap::<_, Option<SymbolFqdn>>::new();
        let declaration_limit = limits
            .declarations_max()
            .min(bound(self.publication.symbols));
        let edges = edges
            .into_values()
            .filter(|edge| edge.existing.is_some() || edge.site.0 == edge.file.module)
            .collect::<Vec<_>>();
        for existing in [true, false] {
            for edge in edges
                .iter()
                .filter(|edge| edge.existing.is_some() == existing)
            {
                let key = (&edge.file.unit, edge.caller.range);
                let caller = match callers.entry(key) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.publish_ecmascript_callback(
                            owner,
                            edge.file,
                            edge.caller,
                            &objects,
                            declaration_limit,
                            kind == EdgeKind::Reads,
                        )?)
                    }
                };
                if let Some(caller) = caller {
                    if let Some(index) = edge.existing {
                        self.edges[index].from.clone_from(caller);
                    } else {
                        let mut edge =
                            super::file_modules::protocol_use((edge.site.0, edge.site.1.clone()));
                        edge.from.clone_from(caller);
                        self.edges.push(edge);
                    }
                }
            }
        }
        Ok(())
    }

    /// A checked callback can read a local name even when the enclosing call or
    /// a member on that value has no resolved target.
    fn retain_checked_callback_local_reads(
        &self,
        edges: &mut BTreeMap<CallbackEdgeKey<'_>, CallbackEdge<'_, '_>>,
    ) {
        let variables = self
            .objects
            .iter()
            .filter(|object| object.kind.0 == "variable")
            .filter_map(|object| Some((object.fqdn.as_ref()?.as_str(), object.name.as_str())))
            .collect::<BTreeMap<_, _>>();
        let mut locals = BTreeMap::new();
        for row in self.declarations.iter().filter(|row| {
            row.source_complete
                && row.origin.source_kind == SourceKind::Authored
                && row.syntax_element_kind.as_deref() == Some("variable_declarator")
        }) {
            if let Some(&name) = variables.get(row.symbol.as_str()) {
                locals
                    .entry((row.unit.as_str(), row.symbol.as_str()))
                    .and_modify(|known| *known = None)
                    .or_insert(Some(name));
            }
        }
        edges.retain(|&(unit, start, end, _, target), edge| {
            locals
                .get(&(unit, target))
                .copied()
                .flatten()
                .is_some_and(|name| {
                    source_text(edge.file.file.file.source(), ByteRange { start, end })
                        == Some(name)
                })
        });
    }

    fn ecmascript_callback_files<'file>(
        &self,
        analyzed: &'file [AnalyzedFile],
        kind: EdgeKind,
    ) -> BTreeMap<&'file CoreSourceUnitId, CallbackFile<'file>> {
        let modules = self
            .objects
            .iter()
            .filter(|object| object.kinds.contains(&SymbolKind::Module))
            .filter_map(|object| object.fqdn.as_ref())
            .collect::<BTreeSet<_>>();
        let mut complete = BTreeMap::new();
        for row in &self.declarations {
            if row.source_complete && modules.contains(&row.symbol) {
                complete
                    .entry(row.symbol.as_str())
                    .and_modify(|candidate| *candidate = None)
                    .or_insert(Some(row));
            }
        }
        analyzed
            .iter()
            .filter_map(|file| {
                let origin = file.placement.unit();
                let unit = wire_unit(origin);
                let module = file.placement.logical_identity(".")?;
                let declaration = (*complete.get(module.as_str())?)?;
                if declaration.unit != unit
                    || declaration.range.start != 0
                    || declaration.source != file.file.source()
                {
                    return None;
                }
                let scopes = callback_scopes(file)?;
                let lines = line_starts(file.file.source());
                let member_receivers = if kind == EdgeKind::Reads {
                    checked_member_receivers(file)
                } else {
                    BTreeMap::new()
                };
                Some((
                    origin,
                    CallbackFile {
                        file,
                        module,
                        unit,
                        lines,
                        scopes,
                        member_receivers,
                    },
                ))
            })
            .collect()
    }

    fn publish_ecmascript_callback(
        &mut self,
        owner: &SymbolNamespace,
        file: &CallbackFile<'_>,
        caller: Callback,
        objects: &BTreeSet<SymbolFqdn>,
        declaration_limit: usize,
        reuse_existing: bool,
    ) -> Result<Option<SymbolFqdn>, RiftError> {
        if self.symbols_truncated {
            return Ok(None);
        }
        let module = SymbolFqdn::parse(file.module.as_str())?;
        let name = format!("$callback#{}", caller.ordinal);
        let qualified = module.path().clone().child(name.clone());
        let language = file.file.file.syntax().language();
        let Ok(identity) = SymbolFqdn::new(owner.clone(), language, &qualified) else {
            return Ok(None);
        };
        let id = identity.clone();
        if objects.contains(&id) {
            return Ok((reuse_existing && self.retained_callback(file, caller, &id)).then_some(id));
        }
        let limit = bound(self.publication.symbols);
        if self.objects.len() >= limit || self.declarations.len() >= declaration_limit {
            self.symbols_truncated = true;
            self.warn(truncation(
                "declarations",
                u64::try_from(declaration_limit).unwrap_or(u64::MAX),
            ));
            return Ok(None);
        }
        let Some(source) = source_text(file.file.file.source(), caller.range) else {
            return Ok(None);
        };
        let path = wire_path(file.file.file.path());
        let bytes = caller.range.end - caller.range.start;
        if !self.retained_source_fits(bytes) {
            self.warn(PackageAnalysisWarning::SourceTruncated {
                path,
                dropped: bytes,
            });
            return Ok(None);
        }
        let facts = PortableSymbolFacts::new(
            language.clone(),
            &name,
            &name,
            ExactKind("function".to_owned()),
        )
        .kinds(vec![SymbolKind::Value, SymbolKind::Callable]);
        let origin = file.file.placement.origin();
        let mut object = AssembledSymbol::wire_facts(&facts, origin);
        object.fqdn = Some(id.clone());
        object.container = Some(SymbolFqdn::parse(file.module.as_str())?);
        object.document_local = true;
        let retained = self.retained(source, &path, 1)?;
        let mut declaration = PackageSymbol {
            symbol: id.clone(),
            origin: object.origin.clone(),
            unit: file.unit.clone(),
            range: TextRange {
                start: caller.range.start,
                end: caller.range.end,
            },
            syntax_element_kind: Some(caller.kind.to_owned()),
            line: line_of(&file.lines, caller.range.start),
            signature_indices: Vec::new(),
            type_indices: Vec::new(),
            documentation_indices: Vec::new(),
            source: retained.text,
            source_complete: retained.complete,
            public: false,
            digest: Digest(String::new()),
        };
        declaration.digest = digest_of(&declaration, owner)?;
        self.objects.push(object);
        self.declarations.push(declaration);
        Ok(Some(id))
    }

    fn retained_callback(
        &self,
        file: &CallbackFile<'_>,
        caller: Callback,
        id: &SymbolFqdn,
    ) -> bool {
        let object = self.objects.iter().any(|object| {
            object.fqdn.as_ref() == Some(id)
                && object.document_local
                && object
                    .container
                    .as_ref()
                    .is_some_and(|owner| owner.as_str() == file.module.as_str())
        });
        object
            && self.declarations.iter().any(|declaration| {
                declaration.symbol == *id
                    && declaration.unit == file.unit
                    && declaration.range.start == caller.range.start
                    && declaration.range.end == caller.range.end
                    && declaration.source_complete
                    && declaration.syntax_element_kind.as_deref() == Some(caller.kind)
                    && source_text(file.file.file.source(), caller.range)
                        == Some(declaration.source.as_str())
            })
    }
}

fn checked_callback_edges<'call, 'file>(
    files: &'call BTreeMap<&CoreSourceUnitId, CallbackFile<'file>>,
    uses: &'call [(&'call SymbolFqdn, StaticUse<'call>)],
    objects: &BTreeSet<SymbolFqdn>,
    kind: EdgeKind,
) -> BTreeMap<CallbackEdgeKey<'call>, CallbackEdge<'call, 'file>> {
    let objects = objects
        .iter()
        .map(SymbolFqdn::as_str)
        .collect::<BTreeSet<_>>();
    uses.iter()
        .filter_map(|(from, site)| {
            if site.kind != kind || !objects.contains(super::file_modules::target(site).as_str()) {
                return None;
            }
            let occurrence = site.source;
            let file = files.get(occurrence.unit())?;
            let range = occurrence.range();
            if kind == EdgeKind::Calls {
                let callee_span = site.callee?;
                if callee_span.start < range.start() || range.end() < callee_span.end {
                    return None;
                }
            }
            let caller = file
                .scopes
                .resolve(range.start(), range.end())
                .copied()
                .flatten()?;
            let key = (
                file.unit.as_str(),
                range.start(),
                range.end(),
                from.as_str(),
                super::file_modules::target(site).as_str(),
            );
            Some((
                key,
                CallbackEdge {
                    site: (*from, site),
                    file,
                    caller,
                    existing: None,
                },
            ))
        })
        .collect()
}

/// Which reads in a callback body one pass retains.
#[derive(Clone, Copy)]
enum CallbackReads<'checked> {
    /// Written member accesses and their qualifiers.
    Members,
    /// Plain names read where no function owns the site, outside the checked `CommonJS` modules.
    ModuleNames(&'checked BTreeSet<String>),
}

/// A plain name read that the module owns, outside any written member access.
fn retain_module_name_reads(edges: &mut BTreeMap<CallbackEdgeKey<'_>, CallbackEdge<'_, '_>>) {
    let mut qualified = BTreeSet::new();
    let mut units = BTreeSet::new();
    for candidate in edges.values() {
        let unit = candidate.file.unit.as_str();
        if units.insert(unit) {
            for (member, receiver) in &candidate.file.member_receivers {
                for site in [member, receiver] {
                    qualified.insert((unit, site.start, site.end));
                }
            }
        }
    }
    edges.retain(|&(unit, start, end, from, _), edge| {
        from == edge.file.module.as_str() && !qualified.contains(&(unit, start, end))
    });
}

/// A qualifier is retained only when the complete written access has a resolved Read.
fn retain_checked_member_reads(edges: &mut BTreeMap<CallbackEdgeKey<'_>, CallbackEdge<'_, '_>>) {
    let mut written = BTreeSet::new();
    for candidate in edges.values() {
        let range = candidate.site.1.source.range();
        let member = ByteRange {
            start: range.start(),
            end: range.end(),
        };
        let Some(receiver) = candidate.file.member_receivers.get(&member) else {
            continue;
        };
        let unit = candidate.file.unit.as_str();
        let from = candidate.site.0.as_str();
        for site in [member, *receiver] {
            written.insert((unit, site.start, site.end, from));
        }
    }
    edges.retain(|&(unit, start, end, from, _), _| written.contains(&(unit, start, end, from)));
}

fn checked_member_receivers(file: &AnalyzedFile) -> BTreeMap<ByteRange, ByteRange> {
    let Some(facts) = file.file.syntax().static_facts() else {
        return BTreeMap::new();
    };
    facts
        .members()
        .iter()
        .filter(|member| member.member.is_some())
        .map(|member| (member.range, member.receiver))
        .collect()
}

fn stored_callback_edge_key(edge: &StoredEdge, kind: EdgeKind) -> Option<CallbackEdgeKey<'_>> {
    if edge.provider != EdgeProvider::Static || edge.kinds != [kind] {
        return None;
    }
    let site = edge.occurrence.as_ref()?;
    Some((
        site.unit.as_str(),
        site.range.start,
        site.range.end,
        edge.from.as_str(),
        edge.to.as_str(),
    ))
}

struct CallbackModuleCandidate<'file> {
    file: &'file AnalyzedFile,
    names: BTreeMap<ByteRange, (u64, &'file str)>,
    scopes: EnclosingDefinitions<Option<Callback>>,
    member_receivers: BTreeMap<ByteRange, ByteRange>,
}

impl<'file> CallbackModuleCandidate<'file> {
    fn new(file: &'file AnalyzedFile) -> Option<Self> {
        let syntax = file.file.syntax();
        if !matches!(
            syntax.shipped_language(),
            Some(ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx)
        ) || crate::static_resolution::is_declaration_file(file.file.path().as_str())
            || syntax.primary_symbols_len() != 0
        {
            return None;
        }
        let facts = syntax.static_facts()?;
        if !facts.has_javascript_module_statement() {
            return None;
        }
        let source = file.file.source();
        let names = facts
            .bindings()
            .iter()
            .filter_map(|binding| {
                let StaticBindingKind::JavaScriptImport {
                    module,
                    export: Some(export),
                } = binding.kind
                else {
                    return None;
                };
                let specifier = source_text(source, module)?;
                let name = source_text(source, binding.name)?;
                (specifier.starts_with("./") || specifier.starts_with("../")).then_some([
                    (binding.name, (export.start, name)),
                    (export, (export.start, name)),
                ])
            })
            .flatten()
            .collect::<BTreeMap<_, _>>();
        if names.is_empty() {
            return None;
        }
        let scopes = callback_scopes(file)?;
        let member_receivers = facts
            .calls()
            .iter()
            .filter_map(|call| match call.callee {
                StaticCallee::Member { receiver, .. } => Some((call.range, receiver)),
                _ => None,
            })
            .collect();
        Some(Self {
            file,
            names,
            scopes,
            member_receivers,
        })
    }
}

#[derive(Default)]
pub(super) struct CallbackModuleSources<'file> {
    pub(super) direct: BTreeSet<&'file CoreSourceUnitId>,
    pub(super) static_members: BTreeSet<&'file CoreSourceUnitId>,
}

/// Selects files where a written anonymous callback calls an independently resolved value import.
pub(super) fn typescript_callback_module_sources<'file>(
    files: &'file [AnalyzedFile],
    semantics: &WorkspaceSemantics,
) -> CallbackModuleSources<'file> {
    let candidates = files
        .iter()
        .filter_map(|file| Some((file.placement.unit(), CallbackModuleCandidate::new(file)?)))
        .collect::<BTreeMap<_, _>>();
    if candidates.is_empty() {
        return CallbackModuleSources::default();
    }
    let mut imports = BTreeMap::<_, BTreeSet<_>>::new();
    let mut calls = BTreeSet::new();
    let mut reads = BTreeSet::new();
    for occurrence in semantics.static_occurrences() {
        let unit = occurrence.binding.unit();
        let Some((&unit, candidate)) = candidates.get_key_value(unit) else {
            continue;
        };
        let NormalizedTarget::Symbol(target) = &occurrence.target else {
            continue;
        };
        let source = occurrence.binding.range();
        let span = ByteRange {
            start: source.start(),
            end: source.end(),
        };
        if occurrence.role == ReferenceRole::Import
            && let Some(&selector) = candidate.names.get(&span)
        {
            imports.entry((unit, target)).or_default().insert(selector);
        } else if occurrence.role == ReferenceRole::Call
            && candidate
                .scopes
                .containing(source.start(), source.end())
                .is_some_and(|mut scopes| {
                    scopes.next().is_some_and(Option::is_some) && scopes.all(Option::is_some)
                })
        {
            calls.insert((unit, target, candidate.member_receivers.get(&span).copied()));
        } else if occurrence.role == ReferenceRole::Read {
            reads.insert((unit, target, span));
        }
    }
    let member_targets = calls
        .iter()
        .filter_map(|&(_, target, receiver)| receiver.map(|_| target))
        .collect();
    let containers = checked_static_member_containers(semantics, &member_targets);
    let mut direct = BTreeMap::<_, BTreeSet<_>>::new();
    let mut static_members = BTreeMap::<_, BTreeSet<_>>::new();
    for (unit, target, receiver) in calls {
        if let Some(selectors) = imports.get(&(unit, target)) {
            direct
                .entry(unit)
                .or_default()
                .extend(selectors.iter().map(|&(position, _)| position));
        }
        if let Some(receiver) = receiver
            && let Some(&class) = containers.get(target)
            && reads.contains(&(unit, class, receiver))
            && let Some(selectors) = imports.get(&(unit, class))
            && let Some(candidate) = candidates.get(unit)
            && let Some(name) = source_text(candidate.file.file.source(), receiver)
        {
            static_members.entry(unit).or_default().extend(
                selectors
                    .iter()
                    .filter_map(|&(position, local)| (local == name).then_some(position)),
            );
        }
    }
    let admitted = |witnesses: BTreeMap<_, _>| {
        witnesses
            .into_iter()
            .filter_map(|(unit, names)| {
                let candidate = candidates.get(unit)?;
                has_checked_value_import(candidate.file, &names).then_some(unit)
            })
            .collect()
    };
    CallbackModuleSources {
        direct: admitted(direct),
        static_members: admitted(static_members),
    }
}

fn checked_static_member_containers<'graph>(
    semantics: &'graph WorkspaceSemantics,
    targets: &BTreeSet<&SymbolFqdn>,
) -> BTreeMap<&'graph SymbolFqdn, &'graph SymbolFqdn> {
    if targets.is_empty() {
        return BTreeMap::new();
    }
    let graph = semantics.graph();
    graph
        .records()
        .iter()
        .filter_map(|record| {
            let id = record.identity().filter(|id| targets.contains(id))?;
            let mut declarations = record.contributions().iter();
            let contribution = graph.contribution(declarations.next()?)?;
            let facts = contribution.facts()?;
            if declarations.next().is_some()
                || contribution.source().is_none()
                || !facts.symbol_kinds().contains(&SymbolKind::Static)
            {
                return None;
            }
            Some((id, graph.identity_for(facts.container_reference()?)?))
        })
        .collect()
}

/// Checks the original value selectors only after a resolved invocation supplies a witness.
fn has_checked_value_import(file: &AnalyzedFile, names: &BTreeSet<u64>) -> bool {
    let facts = file.file.syntax();
    let Some(limits) = facts.syntax_limits() else {
        return false;
    };
    let dialect = if facts.shipped_language() == Some(ShippedLanguage::TypeScriptTsx) {
        TypeScriptDialect::Tsx
    } else {
        TypeScriptDialect::TypeScript
    };
    let source = file.file.source();
    let Ok(document) = dialect.provider().analyze(
        SyntaxSource {
            path: file.file.path(),
            text: source,
        },
        limits,
    ) else {
        return false;
    };
    if document.facts().has_errors() {
        return false;
    }
    let nodes = document.syntax_elements();
    nodes.iter().any(|selector| {
        if selector.kind != "import_specifier" || !names.contains(&selector.range.start) {
            return false;
        }
        let Some((list, clause, statement)) = selector
            .parent
            .and_then(|index| nodes.get(index))
            .and_then(|list| Some((list, nodes.get(list.parent?)?)))
            .and_then(|(list, clause)| Some((list, clause, nodes.get(clause.parent?)?)))
        else {
            return false;
        };
        list.kind == "named_imports"
            && clause.kind == "import_clause"
            && statement.kind == "import_statement"
            && statement.parent == Some(0)
            && source_text(
                source,
                ByteRange {
                    start: statement.range.start,
                    end: clause.range.start,
                },
            )
            .is_some_and(|prefix| prefix.trim_end() == "import")
    })
}

fn callback_scopes(file: &AnalyzedFile) -> Option<EnclosingDefinitions<Option<Callback>>> {
    let syntax = file.file.syntax();
    if !matches!(
        syntax.shipped_language(),
        Some(
            ShippedLanguage::JavaScript
                | ShippedLanguage::TypeScript
                | ShippedLanguage::TypeScriptTsx
        )
    ) || syntax.has_errors()
        || syntax.left_out_declaration_count() != 0
    {
        return None;
    }
    let facts = syntax.static_facts()?;
    let calls = facts
        .calls()
        .iter()
        .map(|call| call.range)
        .collect::<BTreeSet<_>>();
    let arguments = facts
        .function_contexts()
        .iter()
        .filter_map(|(range, context)| {
            matches!(context, StaticFunctionContext::Argument { call, .. } if calls.contains(call))
                .then_some(*range)
        })
        .collect::<BTreeSet<_>>();
    if arguments.is_empty() {
        return None;
    }
    let block_functions = facts
        .function_scopes()
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    let function_values = facts
        .function_values()
        .iter()
        .filter_map(|(range, value)| (range == value).then_some(*range))
        .collect::<BTreeSet<_>>();
    let scopes = function_values
        .into_iter()
        .enumerate()
        .map(|(ordinal, range)| {
            let callback = if arguments.contains(&range) {
                anonymous_kind(file.file.source(), range, block_functions.contains(&range)).map(
                    |kind| Callback {
                        range,
                        ordinal,
                        kind,
                    },
                )
            } else {
                None
            };
            (range.start, range.end, callback)
        });
    let named = syntax
        .symbols()
        .iter()
        .filter(|symbol| symbol.kinds.contains(&SymbolKind::Callable))
        .map(|symbol| (symbol.range.start, symbol.range.end, None));
    let deferred = facts
        .static_blocks()
        .iter()
        .map(|range| (range.start, range.end, None));
    Some(EnclosingDefinitions::new(
        named.chain(deferred).chain(scopes),
    ))
}

fn anonymous_kind(source: &str, range: ByteRange, block: bool) -> Option<&'static str> {
    if !block {
        return Some("arrow_function");
    }
    // The captured range is a checked function expression. A name or ambiguous written
    // prefix before its parameter list leaves any established caller unchanged.
    let written = source_text(source, range)?;
    let written = written
        .strip_prefix("async")
        .map_or(written, str::trim_start);
    let parameters = written.strip_prefix("function")?.trim_start();
    parameters.starts_with('(').then_some("function_expression")
}

fn source_text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}
