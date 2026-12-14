//! Written arguments of Calls owned by admitted anonymous JavaScript callbacks.

mod quoted;

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::PortableSymbolFacts;
use rift_error::RiftError;
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::index::{PackageAnalysisWarning, PackageSymbol, StoredEdge};
use rift_protocol::read::{
    Digest, EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, SourceUnitSpan,
    SymbolKind, TextRange,
};
use rift_provider::AssembledSymbol;
use rift_syntax::{ByteRange, StaticCallee, SyntaxSymbol};

use super::{Callback, CallbackFile, source_text, stored_callback_edge_key};
use crate::ExactPackageLimits;
use crate::analyzer::{AnalyzedFile, Records, bound, digest_of, line_of, truncation, wire_path};

struct ArgumentProperty<'file, 'source> {
    file: &'file CallbackFile<'source>,
    property: &'file SyntaxSymbol,
    name: ByteRange,
    callback: SymbolFqdn,
}

impl Records {
    /// Places argument properties after the earlier declarations and their edges.
    pub(in crate::analyzer) fn retain_javascript_callback_argument_properties(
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
        let files = self.ecmascript_callback_files(analyzed, EdgeKind::Calls);
        let mut occupied = BTreeSet::new();
        let mut callbacks = BTreeMap::new();
        for object in &self.objects {
            if let Some(id) = &object.fqdn {
                occupied.insert(id.clone());
                if object.document_local
                    && object.name.starts_with("$callback#")
                    && object.kinds.contains(&SymbolKind::Callable)
                {
                    callbacks.insert(id.as_str(), object);
                }
            }
        }
        if callbacks.is_empty() {
            return Ok(());
        }
        let mut declarations = BTreeMap::new();
        let mut placed = BTreeMap::<_, BTreeSet<_>>::new();
        for declaration in &self.declarations {
            let range = ByteRange {
                start: declaration.range.start,
                end: declaration.range.end,
            };
            placed.entry(&declaration.unit).or_default().insert(range);
            if callbacks.contains_key(declaration.symbol.as_str()) {
                declarations
                    .entry(declaration.symbol.as_str())
                    .and_modify(|candidate| *candidate = None)
                    .or_insert(Some(declaration));
            }
        }
        let files_by_unit = files
            .values()
            .filter(|file| {
                ShippedLanguage::of(file.file.file.syntax().language())
                    == Some(ShippedLanguage::JavaScript)
            })
            .map(|file| (file.unit.as_str(), file))
            .collect::<BTreeMap<_, _>>();
        let mut calls = BTreeMap::<_, BTreeMap<_, Option<SymbolFqdn>>>::new();
        for edge in &self.edges {
            let Some((unit, start, end, caller, _)) =
                stored_callback_edge_key(edge, EdgeKind::Calls)
            else {
                continue;
            };
            let (Some(file), Some(object), Some(Some(declaration))) = (
                files_by_unit.get(unit),
                callbacks.get(caller),
                declarations.get(caller),
            ) else {
                continue;
            };
            let Some(Some(callback)) = file.scopes.resolve(start, end) else {
                continue;
            };
            if declaration.unit != file.unit
                || declaration.range != wire_range(callback.range)
                || !declaration.source_complete
                || !declaration.source.ends_with('}')
                || source_text(file.file.file.source(), callback.range)
                    != Some(declaration.source.as_str())
                || object.container.as_ref().map(SymbolFqdn::as_str) != Some(file.module.as_str())
                || object.name != format!("$callback#{}", callback.ordinal)
            {
                continue;
            }
            calls
                .entry(unit)
                .or_default()
                .entry(ByteRange { start, end })
                .and_modify(|candidate| *candidate = None)
                .or_insert_with(|| Some(edge.from.clone()));
        }
        let mut candidates = Vec::new();
        for (unit, calls) in calls {
            let file = files_by_unit[unit];
            if let Some(placed) = placed.get(&file.unit) {
                let caller = |range| calls.get(&range).and_then(Option::as_ref);
                for (property, name, callback, _) in
                    argument_properties(file, caller, placed, false)
                {
                    candidates.push(ArgumentProperty {
                        file,
                        property,
                        name,
                        callback: callback.clone(),
                    });
                }
            }
        }
        self.publish_callback_argument_properties(owner, limits, candidates, &mut occupied)
    }

    /// Retains written literal properties under an exact anonymous function argument.
    pub(in crate::analyzer) fn retain_written_callback_argument_properties(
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
        let files = self.ecmascript_callback_files(analyzed, EdgeKind::Calls);
        let mut placed = BTreeMap::<_, BTreeSet<_>>::new();
        for row in &self.declarations {
            let range = ByteRange {
                start: row.range.start,
                end: row.range.end,
            };
            placed.entry(row.unit.clone()).or_default().insert(range);
        }
        let mut occupied = self
            .objects
            .iter()
            .filter_map(|row| row.fqdn.clone())
            .collect();
        let declaration_limit = limits
            .declarations_max()
            .min(bound(self.publication.symbols));
        for file in files.values().filter(|file| {
            ShippedLanguage::of(file.file.file.syntax().language())
                == Some(ShippedLanguage::JavaScript)
        }) {
            let Some(placed) = placed.get(&file.unit) else {
                continue;
            };
            let mut callers = BTreeMap::<_, Option<SymbolFqdn>>::new();
            let mut retained_callers = BTreeMap::<_, Option<SymbolFqdn>>::new();
            let caller = |range| written_callback(file, range);
            for (property, name, callback, member) in
                argument_properties(file, caller, placed, false)
            {
                if self.symbols_truncated {
                    return Ok(());
                }
                let id = match callers.entry(callback.range) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(self.publish_ecmascript_callback(
                            owner,
                            file,
                            callback,
                            &occupied,
                            declaration_limit,
                            false,
                        )?)
                    }
                };
                let id = if id.is_none() && member && placed.contains(&callback.range) {
                    match retained_callers.entry(callback.range) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(self.publish_ecmascript_callback(
                                owner,
                                file,
                                callback,
                                &occupied,
                                declaration_limit,
                                true,
                            )?)
                        }
                    }
                } else {
                    id
                };
                if let Some(id) = id {
                    occupied.insert(id.clone());
                    self.publish_callback_argument_properties(
                        owner,
                        limits,
                        [ArgumentProperty {
                            file,
                            property,
                            name,
                            callback: id.clone(),
                        }],
                        &mut occupied,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn publish_callback_argument_properties<'file, 'source: 'file>(
        &mut self,
        owner: &SymbolNamespace,
        limits: ExactPackageLimits,
        candidates: impl IntoIterator<Item = ArgumentProperty<'file, 'source>>,
        occupied: &mut BTreeSet<SymbolFqdn>,
    ) -> Result<(), RiftError> {
        let symbol_limit = bound(self.publication.symbols);
        let declaration_limit = limits.declarations_max().min(symbol_limit);
        for ArgumentProperty {
            file,
            property,
            name,
            callback,
        } in candidates
        {
            let Some(identity) = argument_property_identity(owner, property, &callback)? else {
                continue;
            };
            let id = identity.clone();
            let language = identity.language();
            if !occupied.insert(id.clone()) {
                continue;
            }
            if self.objects.len() >= symbol_limit || self.declarations.len() >= declaration_limit {
                self.symbols_truncated = true;
                self.warn(truncation(
                    "declarations",
                    u64::try_from(declaration_limit).unwrap_or(u64::MAX),
                ));
                break;
            }
            let Some(source) = source_text(file.file.file.source(), property.range) else {
                continue;
            };
            let path = wire_path(file.file.file.path());
            let bytes = property.range.end - property.range.start;
            if !self.retained_source_fits(bytes) {
                self.warn(PackageAnalysisWarning::SourceTruncated {
                    path,
                    dropped: bytes,
                });
                continue;
            }
            let facts = PortableSymbolFacts::new(
                language.clone(),
                &property.name,
                &property.qualified_name,
                ExactKind(property.kind.to_owned()),
            )
            .kinds(property.kinds.clone());
            let mut object = AssembledSymbol::wire_facts(&facts, file.file.placement.origin());
            object.fqdn = Some(id.clone());
            object.container = Some(callback.clone());
            object.document_local = true;
            let retained = self.retained(source, &path, 1)?;
            let mut declaration = PackageSymbol {
                symbol: id.clone(),
                origin: object.origin.clone(),
                unit: file.unit.clone(),
                range: wire_range(property.range),
                syntax_element_kind: property.syntax_element_kind.map(str::to_owned),
                line: line_of(&file.lines, property.range.start),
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
            if self.edges.len() < limits.edges_max() {
                self.edges.push(StoredEdge {
                    target_source: None,
                    target_revision: None,
                    producer: None,
                    from: callback,
                    to: id,
                    kind: ExactKind(EdgeKind::Contains.as_ref().to_owned()),
                    kinds: vec![EdgeKind::Contains],
                    occurrence: Some(SourceUnitSpan {
                        unit: file.unit.clone(),
                        range: wire_range(name),
                    }),
                    provider: EdgeProvider::Static,
                    derivation: EdgeDerivation::Resolution,
                    confidence: None,
                    extensions: Extensions::default(),
                });
            } else {
                self.warn(truncation(
                    "edges",
                    u64::try_from(limits.edges_max()).unwrap_or(u64::MAX),
                ));
            }
        }
        Ok(())
    }
}

fn argument_property_identity(
    owner: &SymbolNamespace,
    property: &SyntaxSymbol,
    container: &SymbolFqdn,
) -> Result<Option<SymbolFqdn>, RiftError> {
    let parent = SymbolFqdn::parse(container.as_str())?;
    let path = parent.path().clone().child(format!(
        "{}#{}",
        property.name, property.declaration_ordinal
    ));
    Ok(parent
        .matches_namespace(owner)
        .then(|| parent.with_path(&path).ok())
        .flatten())
}

fn written_callback(file: &CallbackFile<'_>, range: ByteRange) -> Option<Callback> {
    let callback = *file.scopes.resolve(range.start, range.end)?.as_ref()?;
    source_text(file.file.file.source(), callback.range)?
        .ends_with('}')
        .then_some(callback)
}

fn argument_properties<'file, Owner: Copy>(
    file: &'file CallbackFile<'_>,
    caller: impl Fn(ByteRange) -> Option<Owner>,
    placed: &BTreeSet<ByteRange>,
    quoted: bool,
) -> Vec<(&'file SyntaxSymbol, ByteRange, Owner, bool)> {
    let syntax = file.file.file.syntax();
    let Some(facts) = syntax.static_facts() else {
        return Vec::new();
    };
    let source = file.file.file.source();
    let mut calls = BTreeMap::new();
    for call in facts.calls() {
        if let Some(callback) = caller(call.range)
            && matches!(
                call.callee,
                StaticCallee::Direct | StaticCallee::Member { .. }
            )
        {
            calls
                .entry(call.range.end)
                .and_modify(|candidate| *candidate = None)
                .or_insert(Some((call, callback)));
        }
    }
    let members = facts
        .body_members()
        .iter()
        .map(|member| (member.member, member))
        .collect::<BTreeMap<_, _>>();
    let mut names = BTreeMap::<&str, usize>::new();
    let mut fields = BTreeMap::new();
    for property in syntax
        .symbols()
        .iter()
        .filter(|symbol| symbol.kind == "property")
    {
        *names.entry(property.qualified_name.as_str()).or_default() += 1;
        let (Some(member), Some(name)) = (members.get(&property.item_range), property.name_range)
        else {
            continue;
        };
        let Some(Some((call, callback))) = calls.get(&member.holder.end) else {
            continue;
        };
        let Some(written) = source_text(source, name) else {
            continue;
        };
        let literal = quoted::is_simple_quoted_name(written);
        if property.syntax_element_kind != Some("pair")
            || property.kinds.contains(&SymbolKind::Public)
            || !member.body.encloses(property.item_range)
            || !member.holder.encloses(member.body)
            || !call.range.encloses(member.holder)
            || call.callee_range.end > member.holder.start
            || !source_text(source, member.holder)
                .is_some_and(|text| text.starts_with('(') && text.ends_with(')'))
            || (written != property.name
                && (!literal || quoted::unquoted_name(written) != property.name))
            || (written.contains(['\'', '"', '`', '[']) && (!quoted || !literal))
        {
            continue;
        }
        let key = if quoted {
            quoted::unquoted_name(written)
        } else {
            &property.name
        };
        fields
            .entry((member.body, key))
            .and_modify(|candidate| *candidate = None)
            .or_insert(Some((
                property,
                name,
                *callback,
                matches!(call.callee, StaticCallee::Member { .. }),
                literal,
            )));
    }
    let ordinary_bodies = if quoted {
        fields
            .iter()
            .filter_map(|(&(body, _), candidate)| {
                let (property, _, _, _, literal) = candidate.as_ref()?;
                (!literal && placed.contains(&property.range)).then_some(body)
            })
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    fields
        .into_iter()
        .filter_map(|((body, _), candidate)| {
            let (property, name, callback, member, literal) = candidate?;
            let shaped = if quoted {
                literal && ordinary_bodies.contains(&body)
            } else {
                names[property.qualified_name.as_str()] > 1
            };
            (shaped && !placed.contains(&property.range))
                .then_some((property, name, callback, member))
        })
        .collect()
}

fn wire_range(range: ByteRange) -> TextRange {
    TextRange {
        start: range.start,
        end: range.end,
    }
}
