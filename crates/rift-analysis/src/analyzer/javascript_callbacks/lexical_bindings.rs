//! Private ECMAScript bindings in physically admitted callback bodies.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::PortableSymbolFacts;
use rift_error::RiftError;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::index::PackageSymbol;
use rift_protocol::read::{Digest, EdgeKind, ExactKind, SourceAddress, SymbolKind, TextRange};
use rift_provider::AssembledSymbol;
use rift_syntax::{
    ByteRange, EcmaScriptNodeKind, EcmaScriptSymbolKind, StaticBindingKind, SyntaxSymbol,
};

use crate::ExactPackageLimits;
use crate::analyzer::{AnalyzedFile, Records, bound, digest_of, line_of, truncation, wire_path};

use super::{CallbackFile, source_text};

struct Local<'source> {
    symbol: &'source SyntaxSymbol,
    source: &'source str,
    identity: SymbolAddress,
    callback: SymbolAddress,
}

#[derive(Default)]
struct PlacedDeclarations {
    by_range: BTreeMap<(SourceAddress, ByteRange), Vec<usize>>,
    identity_counts: BTreeMap<SymbolAddress, usize>,
}

impl Records {
    /// Owns placed callback locals and splits unplaced TypeScript binding groups.
    pub(in crate::analyzer) fn retain_ecmascript_callback_bindings(
        &mut self,
        owner: &SymbolNamespace,
        analyzed: &[AnalyzedFile],
        limits: ExactPackageLimits,
    ) -> Result<(), RiftError> {
        if self.symbols_truncated
            || !matches!(owner, SymbolNamespace::Package { manager, .. } if manager == "npm")
        {
            return Ok(());
        }
        let mut occupied = self
            .objects
            .iter()
            .filter_map(|object| object.fqdn.clone())
            .collect::<BTreeSet<_>>();
        let mut declarations = PlacedDeclarations::default();
        for (index, row) in self.declarations.iter().enumerate() {
            declarations
                .by_range
                .entry((
                    row.unit.clone(),
                    ByteRange {
                        start: row.range.start,
                        end: row.range.end,
                    },
                ))
                .or_default()
                .push(index);
            *declarations
                .identity_counts
                .entry(row.symbol.clone())
                .or_default() += 1;
        }
        let files = self.ecmascript_callback_files(analyzed, EdgeKind::Calls);
        for file in files.values() {
            self.own_placed_callback_bindings(owner, file, limits, &mut occupied, &declarations)?;
        }
        let placed = self
            .declarations
            .iter()
            .fold(BTreeMap::new(), |mut by_unit, row| {
                by_unit
                    .entry(row.unit.clone())
                    .or_insert_with(BTreeSet::new)
                    .insert(ByteRange {
                        start: row.range.start,
                        end: row.range.end,
                    });
                by_unit
            });
        for file in files.values().filter(|file| {
            ShippedLanguage::of(file.file.file.syntax().language())
                .is_some_and(ShippedLanguage::is_typescript)
                && !crate::static_resolution::is_declaration_file(file.file.file.path().as_str())
        }) {
            let Some(ranges) = placed.get(&file.unit) else {
                continue;
            };
            for group in self.checked_typescript_callbacks(file, ranges, &occupied) {
                if group.iter().any(|local| occupied.contains(&local.identity)) {
                    continue;
                }
                if !self.callback_binding_group_fits(file, &group, limits) {
                    if self.symbols_truncated {
                        return Ok(());
                    }
                    continue;
                }
                for local in group {
                    occupied.insert(local.identity.clone());
                    self.publish_typescript_callback_binding(owner, file, local)?;
                }
            }
        }
        Ok(())
    }

    /// Syntax identifies the physical scope even when its calls have no resolved target.
    fn own_placed_callback_bindings(
        &mut self,
        owner: &SymbolNamespace,
        file: &CallbackFile<'_>,
        limits: ExactPackageLimits,
        occupied: &mut BTreeSet<SymbolAddress>,
        declarations: &PlacedDeclarations,
    ) -> Result<(), RiftError> {
        let syntax = file.file.file.syntax();
        let Some(facts) = syntax.static_facts() else {
            return Ok(());
        };
        let bindings = facts
            .bindings()
            .iter()
            .filter(|binding| binding.kind == StaticBindingKind::Local)
            .map(|binding| (binding.name, binding.scope))
            .collect::<BTreeMap<_, _>>();
        for symbol in syntax.symbols().iter().filter(|symbol| {
            matches!(
                (
                    EcmaScriptSymbolKind::parse(symbol.kind),
                    symbol
                        .syntax_element_kind
                        .and_then(EcmaScriptNodeKind::parse)
                ),
                (
                    Some(EcmaScriptSymbolKind::Variable),
                    Some(EcmaScriptNodeKind::VariableDeclarator)
                ) | (
                    Some(EcmaScriptSymbolKind::Function),
                    Some(EcmaScriptNodeKind::FunctionDeclaration)
                )
            ) && symbol.container.is_none()
        }) {
            let Some(scope) = symbol.name_range.and_then(|name| bindings.get(&name)) else {
                continue;
            };
            let Some(Some(callback)) = file.scopes.resolve(scope.start, scope.end).copied() else {
                continue;
            };
            let Some(indices) = declarations
                .by_range
                .get(&(file.unit.clone(), symbol.item_range))
            else {
                continue;
            };
            let Some(source) = source_text(file.file.file.source(), symbol.item_range) else {
                continue;
            };
            let mut rows = indices.iter().copied().filter(|&index| {
                let row = &self.declarations[index];
                row.source_complete && row.source == source
            });
            let Some(index) = rows.next() else {
                continue;
            };
            if rows.next().is_some() {
                continue;
            }
            let identity = self.declarations[index].symbol.clone();
            if declarations.identity_counts.get(&identity) != Some(&1) {
                continue;
            }
            let Some(callback) = self.publish_ecmascript_callback(
                owner,
                file,
                callback,
                occupied,
                limits
                    .declarations_max()
                    .min(bound(self.publication.symbols)),
                true,
            )?
            else {
                continue;
            };
            occupied.insert(callback.clone());
            for object in self
                .objects
                .iter_mut()
                .filter(|object| object.fqdn.as_ref() == Some(&identity))
            {
                object.container = Some(callback.clone());
                object.document_local = true;
            }
            let row = &mut self.declarations[index];
            row.public = false;
            row.digest = digest_of(row, owner)?;
        }
        Ok(())
    }

    fn checked_typescript_callbacks<'source>(
        &self,
        file: &CallbackFile<'source>,
        placed: &BTreeSet<ByteRange>,
        occupied: &BTreeSet<SymbolAddress>,
    ) -> Vec<Vec<Local<'source>>> {
        let syntax = file.file.file.syntax();
        let Some(facts) = syntax.static_facts() else {
            return Vec::new();
        };
        let Ok(module) = SymbolAddress::parse(file.module.as_str()) else {
            return Vec::new();
        };
        let source = file.file.file.source();
        let mut bindings = BTreeMap::new();
        for binding in facts.bindings() {
            bindings
                .entry(binding.name)
                .and_modify(|scope| *scope = None)
                .or_insert((binding.kind == StaticBindingKind::Local).then_some(binding.scope));
        }
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for symbol in syntax.symbols() {
            // Argument formals already have callback-qualified identities.
            if !symbol.is_typescript_argument_callback_parameter() {
                groups.entry(symbol.name.as_str()).or_default().push(symbol);
            }
        }
        groups
            .into_values()
            .filter_map(|group| {
                if group.len() < 2 {
                    return None;
                }
                let mut scopes = BTreeSet::new();
                let mut identities = BTreeSet::new();
                group
                    .into_iter()
                    .map(|symbol| {
                        if symbol.kind != "variable"
                            || symbol.syntax_element_kind != Some("variable_declarator")
                            || symbol.qualified_name != symbol.name
                            || symbol.container.is_some()
                            || !symbol.documentation.is_empty()
                            || symbol.kinds.iter().any(|kind| {
                                matches!(
                                    kind,
                                    SymbolKind::Public | SymbolKind::Callable | SymbolKind::Type
                                )
                            })
                            || placed.contains(&symbol.range)
                        {
                            return None;
                        }
                        let name = symbol.name_range?;
                        let scope = (*bindings.get(&name)?)?;
                        if source_text(source, name)? != symbol.name
                            || !symbol.range.encloses(name)
                            || !scope.encloses(symbol.item_range)
                            || !scopes.insert(scope)
                        {
                            return None;
                        }
                        let callback = (*file.scopes.resolve(scope.start, scope.end)?)?;
                        let callback =
                            local_identity(&module, format!("$callback#{}", callback.ordinal))
                                .filter(|id| {
                                    occupied.contains(id)
                                        && self.retained_callback(file, callback, id)
                                })?;
                        let identity = local_identity(
                            &module,
                            format!("{}#{}", symbol.name, symbol.declaration_ordinal),
                        )?;
                        if occupied.contains(&identity) || !identities.insert(identity.clone()) {
                            return None;
                        }
                        Some(Local {
                            symbol,
                            source: source_text(source, symbol.range)?,
                            identity,
                            callback,
                        })
                    })
                    .collect()
            })
            .collect()
    }

    fn callback_binding_group_fits(
        &mut self,
        file: &CallbackFile<'_>,
        group: &[Local<'_>],
        limits: ExactPackageLimits,
    ) -> bool {
        let symbols = bound(self.publication.symbols);
        let declarations = limits.declarations_max().min(symbols);
        if self.objects.len().saturating_add(group.len()) > symbols
            || self.declarations.len().saturating_add(group.len()) > declarations
        {
            self.symbols_truncated = true;
            self.warn(truncation(
                "declarations",
                u64::try_from(declarations).unwrap_or(u64::MAX),
            ));
            return false;
        }
        let sizes = group
            .iter()
            .map(|local| local.symbol.range.end - local.symbol.range.start);
        let exceeds_total = self.retained_source.is_some_and(|limit| {
            sizes
                .clone()
                .fold(self.retained_source_bytes, u64::saturating_add)
                > limit.total_bytes_max
        });
        if exceeds_total || sizes.clone().any(|bytes| !self.retained_source_fits(bytes)) {
            self.warn(
                rift_protocol::index::PackageAnalysisWarning::SourceTruncated {
                    path: wire_path(file.file.file.path()),
                    dropped: sizes.fold(0, u64::saturating_add),
                },
            );
            return false;
        }
        true
    }

    fn publish_typescript_callback_binding(
        &mut self,
        owner: &SymbolNamespace,
        file: &CallbackFile<'_>,
        local: Local<'_>,
    ) -> Result<(), RiftError> {
        let Local {
            symbol,
            source,
            identity,
            callback,
        } = local;
        let facts = PortableSymbolFacts::new(
            file.file.file.syntax().language().clone(),
            &symbol.name,
            &symbol.qualified_name,
            ExactKind(symbol.kind.to_owned()),
        )
        .kinds(symbol.kinds.clone());
        let mut object = AssembledSymbol::wire_facts(&facts, file.file.placement.origin());
        object.fqdn = Some(identity.clone());
        object.container = Some(callback);
        object.document_local = true;
        let retained = self.retained(source, &wire_path(file.file.file.path()), 1)?;
        let mut declaration = PackageSymbol {
            symbol: identity,
            origin: object.origin.clone(),
            unit: file.unit.clone(),
            range: TextRange {
                start: symbol.range.start,
                end: symbol.range.end,
            },
            syntax_element_kind: symbol.syntax_element_kind.map(str::to_owned),
            line: line_of(&file.lines, symbol.range.start),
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
        Ok(())
    }
}

fn local_identity(module: &SymbolAddress, name: String) -> Option<SymbolAddress> {
    let identity = module.with_path(&module.path().clone().child(name)).ok()?;
    Some(identity.clone())
}
