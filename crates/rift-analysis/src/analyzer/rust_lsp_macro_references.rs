//! Checks uses of original Rust macro names after admitting their declarations.

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::{FileDigest, ProjectPath, ReferenceRole, SourceRange};
use rift_protocol::identity::SymbolFqdn;
use rift_protocol::index::{PackagePublication, PackageSourceUnit, PackageSymbol, StoredEdge};
use rift_protocol::producer::FactProducer;
use rift_protocol::read::{
    EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, ExtensionKey, Extensions, SourceKind,
    SourceUnitId, SourceUnitSpan, Symbol, TextRange,
};
use rift_syntax::{
    ByteRange, RustGrammarSyntaxKind as K, RustSymbolKind, RustSyntaxProvider, StaticBinding,
    StaticBindingKind, StaticFacts, SyntaxLimits, SyntaxProvider, SyntaxSource,
};

use super::{PackageAnalyzer, file_digest, rust_lsp_operators::checked_units};
use crate::ExactPackageLimits;

/// A written occurrence with one independently identified original macro member.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RustLspMacroReference<'source> {
    /// Package-relative path of the original occurrence.
    pub source: &'source ProjectPath,
    /// Digest of the source the language server used for the occurrence.
    pub source_digest: FileDigest,
    /// Exact range of the original written occurrence.
    pub occurrence: SourceRange,
    /// Package-relative path of the independently selected definition.
    pub target: &'source ProjectPath,
    /// Digest of the source the language server used for the definition.
    pub target_digest: FileDigest,
    /// Exact range of the original macro name declaration.
    pub target_name: SourceRange,
    /// Additional same-unit lexical definition returned for a shorthand field token.
    pub lexical_companion: Option<SourceRange>,
}

/// Supplemental checked edges and the number left out at a bound.
#[derive(Debug, Default)]
pub struct RustLspMacroReferenceEdges {
    /// Authored uses with one existing source owner and one admitted macro target.
    pub edges: Vec<StoredEdge>,
    /// Observations or edges that did not fit the requested bound.
    pub dropped_at_limit: usize,
}

impl PackageAnalyzer {
    /// Builds written Rust macro-use edges after the original targets have been admitted.
    ///
    /// The language server must independently identify the exact original name in a retained
    /// unit. Source syntax distinguishes a call, a field write, a field read, and a reference
    /// to a checked macro-authored item such as a constant.
    /// Established edges consume capacity first.
    #[must_use]
    pub fn rust_lsp_macro_reference_edges(
        publication: &PackagePublication,
        observed: &[RustLspMacroReference<'_>],
        producer: &FactProducer,
        limits: ExactPackageLimits,
    ) -> RustLspMacroReferenceEdges {
        let mut report = RustLspMacroReferenceEdges::default();
        let maximum = limits.edges_max();
        if observed.is_empty() || observed.len() > maximum {
            report.dropped_at_limit = observed.len();
            return report;
        }
        let (source_paths, target_paths) = observed.iter().fold(
            (BTreeSet::new(), BTreeSet::new()),
            |(mut sources, mut targets), row| {
                sources.insert(row.source.as_str());
                targets.insert(row.target.as_str());
                (sources, targets)
            },
        );
        let sources = checked_units(publication, &source_paths);
        let targets = macro_targets(publication, &target_paths);
        let mut shapes = BTreeMap::new();
        let incumbent = incumbent_edges(publication);
        let room = maximum.saturating_sub(publication.edges.len());
        let singleton = unique_uses(
            observed
                .iter()
                .filter(|row| row.lexical_companion.is_none()),
        );
        let shorthand = unique_uses(
            observed
                .iter()
                .filter(|row| row.lexical_companion.is_some()),
        );
        let checked_shorthand = shorthand
            .into_iter()
            .filter(|(site, _)| !singleton.contains_key(site))
            .filter_map(|(_, row)| row);
        for row in singleton
            .values()
            .copied()
            .flatten()
            .chain(checked_shorthand)
        {
            let Some(source) = sources
                .get(row.source.as_str())
                .filter(|unit| unit.digest == row.source_digest)
            else {
                continue;
            };
            let Some(target) = targets
                .get(&(row.target.as_str(), row.target_name))
                .copied()
                .flatten()
                .filter(|target| target.digest == row.target_digest)
            else {
                continue;
            };
            if row.source == row.target && row.occurrence == row.target_name {
                continue;
            }
            let Some(from) = source.callable(row.occurrence) else {
                continue;
            };
            let Some(shape) = shapes
                .entry(row.source.as_str())
                .or_insert_with(|| SourceShapes::capture(row.source, source.unit, limits.syntax()))
            else {
                continue;
            };
            let Some(kinds) = shape.kinds(source.unit, row, target.object) else {
                continue;
            };
            for kind in kinds.iter().copied() {
                let span = row.occurrence;
                let key = (
                    &from.declaration.symbol,
                    &target.declaration.symbol,
                    &source.unit.unit,
                    span.start(),
                    span.end(),
                    kind,
                );
                if incumbent.contains(&key) {
                    continue;
                }
                if report.edges.len() >= room {
                    report.dropped_at_limit += 1;
                    continue;
                }
                report.edges.push(edge(
                    from.declaration,
                    target.declaration,
                    source.unit,
                    span,
                    kind,
                    (producer, &publication.revision),
                ));
            }
        }
        report
    }
}

type Uses<'a> = BTreeMap<(&'a ProjectPath, SourceRange), Option<&'a RustLspMacroReference<'a>>>;

fn unique_uses<'a>(observed: impl Iterator<Item = &'a RustLspMacroReference<'a>>) -> Uses<'a> {
    let mut uses = Uses::new();
    for row in observed {
        uses.entry((row.source, row.occurrence))
            .and_modify(|old| {
                if *old != Some(row) {
                    *old = None;
                }
            })
            .or_insert(Some(row));
    }
    uses
}

#[derive(Clone, Copy)]
struct MacroTarget<'a> {
    declaration: &'a PackageSymbol,
    object: &'a Symbol,
    digest: FileDigest,
}

type MacroTargets<'a> = BTreeMap<(&'a str, SourceRange), Option<MacroTarget<'a>>>;

fn macro_targets<'a>(
    publication: &'a PackagePublication,
    paths: &BTreeSet<&str>,
) -> MacroTargets<'a> {
    let proofs = [
        ExtensionKey("org.lsp.rust-macro-name".to_owned()),
        ExtensionKey(super::module::RUST_MACRO_EXPANSION.to_owned()),
    ];
    let objects = publication
        .objects
        .iter()
        .filter_map(|object| {
            let identity = object.fqdn.as_ref()?;
            let owner = SymbolFqdn::parse(identity.as_str()).ok()?;
            (owner.matches_namespace(&publication.namespace)
                && ShippedLanguage::of(&object.language) == Some(ShippedLanguage::Rust)
                && matches!(
                    object.kind.0.as_str(),
                    RustSymbolKind::ENUM
                        | RustSymbolKind::VARIANT
                        | RustSymbolKind::FIELD
                        | RustSymbolKind::CONSTANT
                )
                && proofs
                    .iter()
                    .any(|proof| object.extensions.0.contains_key(proof)))
            .then_some((identity, object))
        })
        .collect::<BTreeMap<_, _>>();
    let units = publication
        .units
        .iter()
        .filter_map(|unit| {
            if !paths.contains(unit.path.0.as_str())
                || !unit.source_complete
                || ShippedLanguage::of(&unit.language) != Some(ShippedLanguage::Rust)
            {
                return None;
            }
            let digest = FileDigest::of(unit.source.as_bytes());
            (file_digest(digest) == unit.content_digest).then_some((&unit.unit, (unit, digest)))
        })
        .collect::<BTreeMap<_, _>>();
    let mut targets = MacroTargets::new();
    for declaration in &publication.declarations {
        let Some(&object) = objects.get(&declaration.symbol) else {
            continue;
        };
        let Some(&(unit, digest)) = units.get(&declaration.unit) else {
            continue;
        };
        let Ok(range) = SourceRange::new(declaration.range.start, declaration.range.end) else {
            continue;
        };
        if declaration.origin.source_kind != SourceKind::Authored
            || declaration.syntax_element_kind.as_deref() != Some(K::IDENTIFIER)
            || !matches_written(unit, range, &object.name)
        {
            continue;
        }
        targets
            .entry((unit.path.0.as_str(), range))
            .and_modify(|earlier| {
                if earlier.is_some_and(|old| old.declaration.symbol != declaration.symbol) {
                    *earlier = None;
                }
            })
            .or_insert(Some(MacroTarget {
                declaration,
                object,
                digest,
            }));
    }
    targets
}

struct SourceShapes {
    names: BTreeSet<ByteRange>,
    field_roles: BTreeMap<ByteRange, Vec<EdgeKind>>,
    shorthand_fields: BTreeSet<ByteRange>,
    lexical_bindings: BTreeMap<ByteRange, Vec<StaticBinding>>,
    callees: BTreeSet<u64>,
}

impl SourceShapes {
    fn capture(path: &ProjectPath, unit: &PackageSourceUnit, limits: SyntaxLimits) -> Option<Self> {
        let document = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path,
                    text: &unit.source,
                },
                limits,
            )
            .ok()?;
        let facts = document.facts().static_facts()?;
        let mut names = BTreeSet::new();
        let mut real_calls = BTreeSet::new();
        let mut shorthand_fields = BTreeSet::new();
        let mut access_fields = BTreeMap::new();
        let mut unavailable = Vec::new();
        let elements = document.syntax_elements();
        for element in elements {
            let blocked = matches!(
                element.kind,
                K::ERROR | K::MACRO_DEFINITION | K::MACRO_INVOCATION
            ) || element
                .parent
                .and_then(|index| unavailable.get(index))
                .copied()
                == Some(true);
            unavailable.push(blocked);
            if blocked || element.has_error {
                continue;
            }
            if K::FieldIdentifier.matches(element.kind)
                && let Some(parent) = element.parent.and_then(|index| elements.get(index))
                && K::FieldExpression.matches(parent.kind)
            {
                access_fields.insert(parent.range, element.range);
            }
            if K::ShorthandFieldIdentifier.matches(element.kind)
                || element
                    .parent
                    .and_then(|index| elements.get(index))
                    .is_some_and(|parent| K::ShorthandFieldInitializer.matches(parent.kind))
            {
                shorthand_fields.insert(element.range);
            }
            if matches!(
                element.kind,
                K::IDENTIFIER
                    | K::TYPE_IDENTIFIER
                    | K::FIELD_IDENTIFIER
                    | K::SHORTHAND_FIELD_IDENTIFIER
            ) {
                names.insert(element.range);
            } else if K::CallExpression.matches(element.kind) {
                real_calls.insert(element.range);
            }
        }
        let mut field_roles: BTreeMap<_, Vec<_>> = facts
            .rust_field_sites()
            .iter()
            .map(|site| {
                (
                    site.field,
                    vec![if site.literal.is_some() {
                        EdgeKind::Writes
                    } else {
                        EdgeKind::Reads
                    }],
                )
            })
            .collect();
        // Reuse the syntax collector's classification, including both roles for +=.
        for reference in facts.references() {
            if matches!(reference.role, ReferenceRole::Read | ReferenceRole::Write)
                && let Some(field) = access_fields.get(&reference.target)
            {
                field_roles
                    .entry(*field)
                    .or_default()
                    .push(crate::edge::role_kind(reference.role));
            }
        }
        let callees = facts
            .calls()
            .iter()
            .filter_map(|call| {
                real_calls
                    .contains(&call.range)
                    .then_some(call.callee_range.end)
            })
            .collect();
        let lexical_bindings = if shorthand_fields.is_empty() {
            BTreeMap::new()
        } else {
            checked_lexical_bindings(facts, &names)
        };
        Some(Self {
            names,
            field_roles,
            shorthand_fields,
            lexical_bindings,
            callees,
        })
    }

    fn kinds(
        &self,
        unit: &PackageSourceUnit,
        row: &RustLspMacroReference<'_>,
        target: &Symbol,
    ) -> Option<&[EdgeKind]> {
        let range = row.occurrence;
        let bytes = ByteRange {
            start: range.start(),
            end: range.end(),
        };
        if !self.names.contains(&bytes) || !matches_written(unit, range, &target.name) {
            return None;
        }
        if let Some(companion) = row.lexical_companion {
            if !RustSymbolKind::Field.matches(&target.kind.0)
                || !self.shorthand_fields.contains(&bytes)
            {
                return None;
            }
            let roles = self.field_roles.get(&bytes)?.as_slice();
            let [role] = roles else {
                return None;
            };
            return self
                .shorthand_companion(unit, &target.name, range, companion, *role)
                .then_some(roles);
        }
        if RustSymbolKind::Field.matches(&target.kind.0) {
            self.field_roles.get(&bytes).map(Vec::as_slice)
        } else if RustSymbolKind::Variant.matches(&target.kind.0)
            && self.callees.contains(&range.end())
        {
            Some(&[EdgeKind::Calls])
        } else {
            Some(&[EdgeKind::References])
        }
    }

    fn shorthand_companion(
        &self,
        unit: &PackageSourceUnit,
        name: &str,
        use_range: SourceRange,
        companion: SourceRange,
        role: EdgeKind,
    ) -> bool {
        let binding = ByteRange {
            start: companion.start(),
            end: companion.end(),
        };
        let occurrence = ByteRange {
            start: use_range.start(),
            end: use_range.end(),
        };
        let Some(bindings) = self.lexical_bindings.get(&binding) else {
            return false;
        };
        matches_written(unit, companion, name)
            && match role {
                EdgeKind::Reads => binding == occurrence,
                EdgeKind::Writes => {
                    binding != occurrence
                        && bindings.iter().any(|binding| {
                            binding.scope.encloses(occurrence)
                                && binding.available_from <= occurrence.start
                        })
                }
                _ => false,
            }
    }
}

fn checked_lexical_bindings(
    facts: &StaticFacts,
    names: &BTreeSet<ByteRange>,
) -> BTreeMap<ByteRange, Vec<StaticBinding>> {
    let mut checked = BTreeMap::<_, Vec<_>>::new();
    for &binding in facts.bindings() {
        if names.contains(&binding.name)
            && matches!(
                binding.kind,
                StaticBindingKind::Local
                    | StaticBindingKind::Shadow
                    | StaticBindingKind::RustValue { .. }
                    | StaticBindingKind::RustReceiver { .. }
            )
            && !facts
                .unsupported_bindings()
                .iter()
                .any(|range| range.encloses(binding.name))
        {
            checked.entry(binding.name).or_default().push(binding);
        }
    }
    checked
}

fn matches_written(unit: &PackageSourceUnit, range: SourceRange, name: &str) -> bool {
    let (Ok(start), Ok(end)) = (usize::try_from(range.start()), usize::try_from(range.end()))
    else {
        return false;
    };
    unit.source
        .get(start..end)
        .is_some_and(|written| written == name || written.strip_prefix("r#") == Some(name))
}

type EdgeKey<'a> = (
    &'a SymbolFqdn,
    &'a SymbolFqdn,
    &'a SourceUnitId,
    u64,
    u64,
    EdgeKind,
);

fn incumbent_edges(publication: &PackagePublication) -> BTreeSet<EdgeKey<'_>> {
    publication
        .edges
        .iter()
        .filter_map(|edge| {
            let span = edge.occurrence.as_ref()?;
            Some(edge.kinds.iter().map(move |kind| {
                (
                    &edge.from,
                    &edge.to,
                    &span.unit,
                    span.range.start,
                    span.range.end,
                    *kind,
                )
            }))
        })
        .flatten()
        .collect()
}

fn edge(
    source: &PackageSymbol,
    target: &PackageSymbol,
    unit: &PackageSourceUnit,
    range: SourceRange,
    kind: EdgeKind,
    (producer, revision): (&FactProducer, &rift_protocol::revision::Revision),
) -> StoredEdge {
    let word = match kind {
        EdgeKind::Writes => "write",
        EdgeKind::Reads => "read",
        EdgeKind::Calls => "call",
        _ => "reference",
    };
    StoredEdge {
        target_source: Some(SourceUnitSpan {
            unit: target.unit.clone(),
            range: target.range.clone(),
        }),
        target_revision: Some(revision.clone()),
        from: source.symbol.clone(),
        to: target.symbol.clone(),
        kind: ExactKind(word.to_owned()),
        kinds: vec![kind],
        occurrence: Some(SourceUnitSpan {
            unit: unit.unit.clone(),
            range: TextRange {
                start: range.start(),
                end: range.end(),
            },
        }),
        provider: EdgeProvider::Lsp,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
        producer: Some(producer.clone()),
        extensions: Extensions::default(),
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::producer::{FactCoverage, FactKind, ProducerName, ProducerRevision};
    use rift_syntax::ShippedLanguage;

    use super::*;
    use crate::analyzer::{RustLspMacroDefinition, RustLspMacroFile, RustLspMacroItems, fixture};

    const MANIFEST: &str = "[package]\nname='beacon'\nversion='1.0.0'\nedition='2024'\n";
    const SOURCE: &str = r"
macro_rules! define {
    ($name:ident { $variant:ident { $field:ident : $ty:ty }, $count:ident, $other:ident { $other_field:ident : $other_ty:ty } }) => {
        pub enum $name { $variant { $field: $ty }, $count(u8), $other { $other_field: $other_ty } }
    };
}
define!(Node { Leaf { value: u8 }, Count, Branch { value: u16 } });

pub enum Ordinary { Plain { value: u8 } }

pub fn use_nodes(node: Node) -> u8 {
    let value = 9;
    let _incumbent = value;
    let _shorthand = Node::Leaf { value };
    let _leaf = Node::Leaf { value: 7 };
    let _count = Node::Count(1);
    let _plain = Ordinary::Plain { value: 3 };
    match node {
        Node::Leaf { value: written } => written,
        Node::Count(value) => value,
        Node::Branch { value: longer } => longer as u8,
    }
}

pub fn inspect(node: Node) -> u8 {
    match node {
        Node::Leaf { value } => value,
        _ => 0,
    }
}

pub fn unrelated() -> u8 {
    let value = 4;
    value
}";
    const EXPANSION: &str =
        "pub enum Node { Leaf { value: u8 }, Count(u8), Branch { value: u16 } }";

    fn range(context: &str, name: &str) -> SourceRange {
        let start = SOURCE.find(context).expect("written context")
            + context.find(name).expect("written name");
        SourceRange::new(start as u64, (start + name.len()) as u64).expect("written range")
    }

    fn producer() -> FactProducer {
        FactProducer {
            name: ProducerName::parse("rust-analyzer").expect("producer name"),
            revision: ProducerRevision::parse("1").expect("producer revision"),
        }
    }

    fn checked_package(path: &ProjectPath, limits: ExactPackageLimits) -> PackagePublication {
        let mut publication = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![("src/lib.rs", SOURCE)],
            None,
            Some(("Cargo.toml", MANIFEST)),
        )
        .expect("authored fixture")
        .publication()
        .clone();
        let site = PackageAnalyzer::rust_lsp_macro_sites(path, SOURCE, limits.syntax())[0];
        let mut names = PackageAnalyzer::rust_lsp_macro_name_sites(
            path,
            SOURCE,
            site.invocation,
            EXPANSION,
            limits.syntax(),
        );
        names.extend(PackageAnalyzer::rust_lsp_macro_variant_field_sites(
            path,
            SOURCE,
            site.invocation,
            EXPANSION,
            limits.syntax(),
            &names,
        ));
        let digest = FileDigest::of(SOURCE.as_bytes());
        let expansion = RustLspMacroItems {
            site,
            definition: RustLspMacroDefinition {
                path,
                digest,
                range: range("macro_rules! define", "define"),
            },
            expansion: EXPANSION,
            names: &names,
        };
        let admission = PackageAnalyzer::admit_rust_lsp_macro_items(
            &mut publication,
            &[RustLspMacroFile {
                path,
                digest,
                expansions: &[expansion],
            }],
            &producer(),
            limits,
        )
        .expect("macro declarations checked");
        assert_eq!(admission.admitted, 6);
        publication
    }

    fn observation<'source>(
        path: &'source ProjectPath,
        source_context: &str,
        target_context: &str,
        name: &str,
    ) -> RustLspMacroReference<'source> {
        let digest = FileDigest::of(SOURCE.as_bytes());
        RustLspMacroReference {
            source: path,
            source_digest: digest,
            occurrence: range(source_context, name),
            target: path,
            target_digest: digest,
            target_name: range(target_context, name),
            lexical_companion: None,
        }
    }

    #[test]
    fn confirmed_macro_uses_retain_call_write_read_and_reference_roles() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let mut publication = checked_package(&path, limits);
        let written = [
            (
                "Node::Leaf { value: 7",
                "define!(Node",
                "Node",
                "#Node",
                EdgeKind::References,
            ),
            (
                "Node::Leaf { value: 7",
                "define!(Node { Leaf",
                "Leaf",
                "#Node/Leaf",
                EdgeKind::References,
            ),
            (
                "Node::Leaf { value: 7",
                "Leaf { value: u8",
                "value",
                "#Node/Leaf/value",
                EdgeKind::Writes,
            ),
            (
                "Node::Count(1)",
                "value: u8 }, Count",
                "Count",
                "#Node/Count",
                EdgeKind::Calls,
            ),
            (
                "Node::Leaf { value: written",
                "Leaf { value: u8",
                "value",
                "#Node/Leaf/value",
                EdgeKind::Reads,
            ),
            (
                "Node::Count(value)",
                "value: u8 }, Count",
                "Count",
                "#Node/Count",
                EdgeKind::References,
            ),
        ];
        let observed =
            written.map(|(source, target, name, _, _)| observation(&path, source, target, name));
        let checked = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &observed,
            &producer(),
            limits,
        );
        assert_eq!(checked.edges.len(), written.len());
        for ((_, _, _, target, role), (edge, row)) in
            written.into_iter().zip(checked.edges.iter().zip(observed))
        {
            assert!(edge.from.as_str().ends_with("#use_nodes"));
            assert!(edge.to.as_str().ends_with(target));
            assert_eq!(edge.kinds, [role]);
            let occurrence = edge.occurrence.as_ref().expect("exact occurrence");
            assert_eq!(
                (occurrence.range.start, occurrence.range.end),
                (row.occurrence.start(), row.occurrence.end())
            );
        }
        let capacity = limits
            .with_edges(publication.edges.len() + 1)
            .expect("edge capacity");
        let capped = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &observed,
            &producer(),
            capacity,
        );
        assert_eq!(capped.edges, checked.edges[..1]);
        assert_eq!(capped.dropped_at_limit, written.len() - 1);
        assert!(publication.edges.iter().any(|edge| {
            edge.to.as_str().ends_with("#Ordinary/Plain/value")
                && edge.kinds.contains(&EdgeKind::Writes)
        }));
        publication
            .coverage
            .iter_mut()
            .find(|coverage| ShippedLanguage::of(&coverage.language) == Some(ShippedLanguage::Rust))
            .expect("Rust package coverage")
            .facts
            .push(FactCoverage {
                kind: FactKind::Edges,
                producer: Some(producer()),
            });
        publication.edges.extend(checked.edges);
        publication.validate_facts().expect("valid authored edges");
    }

    const STATIC_SOURCE: &str = r"
pub mod api {
    macro_rules! define_type {
        ($name:ident) => { pub struct $name { pub value: u8 } };
    }
    define_type!(Produced);
    pub fn make() -> Produced { Produced { value: 7 } }
    pub fn read() -> u8 { make().value }
    pub fn write() { let mut p = make(); p.value = 1; }
    pub fn compound() { let mut p = make(); p.value += 1; }
    pub struct Ordinary { pub value: u8 }
    pub fn ordinary_read(q: Ordinary) -> u8 { q.value }
    pub fn ordinary_write(mut q: Ordinary) { q.value = 1; }
    pub fn ordinary_compound(mut q: Ordinary) { q.value += 1; }
}";

    fn static_range(context: &str, name: &str) -> SourceRange {
        let start = STATIC_SOURCE.find(context).expect("written context")
            + context.find(name).expect("written name");
        SourceRange::new(start as u64, (start + name.len()) as u64).expect("written range")
    }

    #[test]
    fn statically_expanded_fields_accept_only_uncovered_macro_uses() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let publication = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![("src/lib.rs", STATIC_SOURCE)],
            None,
            Some(("Cargo.toml", MANIFEST)),
        )
        .expect("authored fixture")
        .publication()
        .clone();
        let digest = FileDigest::of(STATIC_SOURCE.as_bytes());
        let observed = |context: &str| RustLspMacroReference {
            source: &path,
            source_digest: digest,
            occurrence: static_range(context, "value"),
            target: &path,
            target_digest: digest,
            target_name: static_range("value: u8", "value"),
            lexical_companion: None,
        };
        let uncovered = [
            (observed("make().value"), "read", vec![EdgeKind::Reads]),
            (observed("p.value = 1"), "write", vec![EdgeKind::Writes]),
            (
                observed("p.value += 1"),
                "compound",
                vec![EdgeKind::Reads, EdgeKind::Writes],
            ),
        ];
        let observations = uncovered.each_ref().map(|(row, _, _)| *row);
        let checked = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &observations,
            &producer(),
            limits,
        );
        let edges = checked
            .edges
            .iter()
            .map(|edge| {
                let range = &edge.occurrence.as_ref().expect("exact occurrence").range;
                (
                    edge.kinds.clone(),
                    edge.from.as_str().to_owned(),
                    edge.to.as_str().to_owned(),
                    (range.start, range.end),
                )
            })
            .collect::<Vec<_>>();
        let root = "rift://symbol/cargo/beacon/~/rust/beacon/api";
        let mut expected = Vec::new();
        for (row, function, kinds) in uncovered {
            assert!(
                publication.edges.iter().all(|edge| {
                    edge.to.as_str() != format!("{root}#Produced/value")
                        || edge.occurrence.as_ref().is_none_or(|occurrence| {
                            (occurrence.range.start, occurrence.range.end)
                                != (row.occurrence.start(), row.occurrence.end())
                        })
                }),
                "static resolution leaves the {function} field access uncovered"
            );
            let ordinary = publication
                .edges
                .iter()
                .filter(|edge| {
                    edge.from.as_str() == format!("{root}#ordinary_{function}")
                        && edge.to.as_str() == format!("{root}#Ordinary/value")
                })
                .flat_map(|edge| edge.kinds.iter().copied())
                .collect::<Vec<_>>();
            assert_eq!(ordinary, kinds, "ordinary {function} control");
            for kind in kinds {
                expected.push((
                    vec![kind],
                    format!("{root}#{function}"),
                    format!("{root}#Produced/value"),
                    (row.occurrence.start(), row.occurrence.end()),
                ));
            }
        }
        assert_eq!(edges, expected);
        let covered = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &[observed("value: 7")],
            &producer(),
            limits,
        );
        assert!(covered.edges.is_empty());
        assert!(publication.edges.iter().any(|edge| {
            edge.to.as_str() == format!("{root}#Produced/value") && edge.kinds == [EdgeKind::Writes]
        }));
    }

    #[test]
    fn macro_uses_refuse_changed_ambiguous_and_non_macro_authority() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let publication = checked_package(&path, limits);
        let written = observation(&path, "Node::Leaf { value: 7", "Leaf { value: u8", "value");
        let rejected = [
            RustLspMacroReference {
                target_digest: FileDigest::of(b"changed target"),
                ..written
            },
            RustLspMacroReference {
                source_digest: FileDigest::of(b"changed source"),
                ..written
            },
            RustLspMacroReference {
                occurrence: written.target_name,
                ..written
            },
            RustLspMacroReference {
                target_name: range("Plain { value: u8", "value"),
                ..written
            },
            RustLspMacroReference {
                occurrence: range("Node::Leaf { value: 7", "Leaf"),
                ..written
            },
        ];
        for row in rejected {
            assert!(
                PackageAnalyzer::rust_lsp_macro_reference_edges(
                    &publication,
                    &[row],
                    &producer(),
                    limits
                )
                .edges
                .is_empty()
            );
        }
        assert!(
            PackageAnalyzer::rust_lsp_macro_reference_edges(
                &publication,
                &[written, rejected[3]],
                &producer(),
                limits,
            )
            .edges
            .is_empty()
        );
        assert_eq!(
            PackageAnalyzer::rust_lsp_macro_reference_edges(
                &publication,
                &[written, written],
                &producer(),
                limits,
            )
            .edges
            .len(),
            1
        );
    }
    const CONSTANT_SOURCE: &str = r"
        pub struct Board;
        macro_rules! table {
            ($module:ident, $associated:ident) => {
                pub const $module: u8 = 1;
                impl Board { pub const $associated: u8 = 2; }
            };
        }
        table!(BASE, SLOT);
        pub const ORDINARY: u8 = 4;
        pub fn use_constants() -> u8 {
            let _opaque = unknown!(BASE);
            BASE + Board::SLOT + ORDINARY
        }
    ";

    #[test]
    fn checked_uses_keep_exact_module_and_associated_constant_anchors() {
        let path = ProjectPath::new("src/lib.rs").expect("authored path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let digest = FileDigest::of(CONSTANT_SOURCE.as_bytes());
        let publication = checked_constant_package(&path, digest, limits);
        let use_of = |context, name| RustLspMacroReference {
            source: &path,
            source_digest: digest,
            occurrence: constant_range(context, name),
            target: &path,
            target_digest: digest,
            target_name: constant_range("table!(BASE, SLOT)", name),
            lexical_companion: None,
        };
        let base = use_of("BASE + Board::SLOT", "BASE");
        let slot = use_of("Board::SLOT + ORDINARY", "SLOT");
        let opaque = use_of("unknown!(BASE)", "BASE");
        let report = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &[base, base, slot, opaque],
            &producer(),
            limits,
        );
        assert_eq!(report.edges.len(), 2);
        for (edge, (row, suffix)) in report
            .edges
            .iter()
            .zip([(base, "#BASE"), (slot, "#Board/SLOT")])
        {
            assert!(edge.from.as_str().ends_with("#use_constants"));
            assert!(edge.to.as_str().ends_with(suffix));
            assert_eq!(edge.kinds, [EdgeKind::References]);
            let occurrence = edge.occurrence.as_ref().expect("original use");
            assert_eq!(
                (occurrence.range.start, occurrence.range.end),
                (row.occurrence.start(), row.occurrence.end())
            );
        }
        for refusal in [
            RustLspMacroReference {
                target_digest: FileDigest::of(b"stale"),
                ..base
            },
            RustLspMacroReference {
                target_name: slot.target_name,
                ..base
            },
            RustLspMacroReference {
                lexical_companion: Some(base.occurrence),
                ..base
            },
            opaque,
        ] {
            assert!(
                PackageAnalyzer::rust_lsp_macro_reference_edges(
                    &publication,
                    &[refusal],
                    &producer(),
                    limits,
                )
                .edges
                .is_empty()
            );
        }
        let tight = limits
            .with_edges(publication.edges.len() + 1)
            .expect("one remaining edge");
        let report = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &[base, slot],
            &producer(),
            tight,
        );
        assert_eq!((report.edges.len(), report.dropped_at_limit), (1, 1));
    }

    fn constant_range(context: &str, name: &str) -> SourceRange {
        let start = CONSTANT_SOURCE.find(context).expect("authored context")
            + context.find(name).expect("authored name");
        SourceRange::new(start as u64, (start + name.len()) as u64).expect("exact source range")
    }

    fn checked_constant_package(
        path: &ProjectPath,
        digest: FileDigest,
        limits: ExactPackageLimits,
    ) -> PackagePublication {
        let mut graph = fixture::package_result_with_metadata(
            ShippedLanguage::Rust,
            vec![(path.as_str(), CONSTANT_SOURCE)],
            None,
            Some(("Cargo.toml", MANIFEST)),
        )
        .expect("authored fixture")
        .publication()
        .clone();
        let site = PackageAnalyzer::rust_lsp_macro_sites(path, CONSTANT_SOURCE, limits.syntax())[0];
        let admitted = PackageAnalyzer::admit_rust_lsp_macro_constants(
            &mut graph,
            &[crate::RustLspMacroConstantFile {
                macros: RustLspMacroFile {
                    path,
                    digest,
                    expansions: &[RustLspMacroItems {
                        site,
                        definition: RustLspMacroDefinition {
                            path,
                            digest,
                            range: constant_range("macro_rules! table", "table"),
                        },
                        expansion: "pub const BASE: u8 = 1; impl Board { pub const SLOT: u8 = 2; }",
                        names: &[],
                    }],
                },
                declarations: &[
                    (constant_range("table!(BASE, SLOT)", "BASE"), false),
                    (constant_range("table!(BASE, SLOT)", "SLOT"), true),
                ],
            }],
            &producer(),
            limits,
        )
        .expect("checked declarations");
        assert_eq!(admitted.admitted, 2);
        graph
    }

    #[test]
    fn shorthand_fields_use_independent_members_and_keep_the_lexical_role() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let publication = checked_package(&path, limits);
        let known = "Leaf { value: u8";
        let write = RustLspMacroReference {
            lexical_companion: Some(range("let value = 9", "value")),
            ..observation(
                &path,
                "let _shorthand = Node::Leaf { value }",
                known,
                "value",
            )
        };
        let read = observation(&path, "Node::Leaf { value } =>", known, "value");
        let read = RustLspMacroReference {
            lexical_companion: Some(read.occurrence),
            ..read
        };
        let report = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &[write, read],
            &producer(),
            limits,
        );
        assert_eq!(report.edges.len(), 2);
        for (edge, (role, observed)) in report
            .edges
            .iter()
            .zip([(EdgeKind::Writes, write), (EdgeKind::Reads, read)])
        {
            assert!(edge.to.as_str().ends_with("#Node/Leaf/value"));
            assert_eq!(edge.kinds, [role]);
            let span = edge.occurrence.as_ref().expect("original field token");
            assert_eq!(
                (span.range.start, span.range.end),
                (observed.occurrence.start(), observed.occurrence.end())
            );
        }
        let tight = limits
            .with_edges(publication.edges.len() + 1)
            .expect("incumbent edge capacity");
        let explicit = observation(&path, "Node::Leaf { value: 7", known, "value");
        assert!(write.occurrence.start() < explicit.occurrence.start());
        let incumbent = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &[explicit],
            &producer(),
            limits,
        );
        let capped = PackageAnalyzer::rust_lsp_macro_reference_edges(
            &publication,
            &[write, read, explicit],
            &producer(),
            tight,
        );
        assert_eq!(capped.edges, incumbent.edges);
        assert_eq!(capped.dropped_at_limit, 2);
    }

    #[test]
    fn shorthand_refuses_explicit_labels_other_scopes_and_competing_members() {
        let path = ProjectPath::new("src/lib.rs").expect("fixture path");
        let limits = ExactPackageLimits::new(1024, 2 * 1024 * 1024);
        let publication = checked_package(&path, limits);
        let known = "Leaf { value: u8";
        let use_context = "let _shorthand = Node::Leaf { value }";
        let binding = range("let value = 9", "value");
        let write = RustLspMacroReference {
            lexical_companion: Some(binding),
            ..observation(&path, use_context, known, "value")
        };
        let explicit = RustLspMacroReference {
            lexical_companion: Some(binding),
            ..observation(&path, "Node::Leaf { value: 7", known, "value")
        };
        let other_field = range("Branch { value: u16", "value");
        let rejected = [
            explicit,
            RustLspMacroReference {
                lexical_companion: Some(range("let value = 4", "value")),
                ..write
            },
            RustLspMacroReference {
                lexical_companion: Some(other_field),
                ..write
            },
            RustLspMacroReference {
                lexical_companion: Some(write.target_name),
                ..write
            },
            RustLspMacroReference {
                lexical_companion: Some(range("let _incumbent = value", "value")),
                ..write
            },
        ];
        for row in rejected {
            assert!(
                PackageAnalyzer::rust_lsp_macro_reference_edges(
                    &publication,
                    &[row],
                    &producer(),
                    limits,
                )
                .edges
                .is_empty(),
                "{row:?}"
            );
        }
        let ambiguous = RustLspMacroReference {
            target_name: other_field,
            ..write
        };
        assert!(
            PackageAnalyzer::rust_lsp_macro_reference_edges(
                &publication,
                &[write, ambiguous],
                &producer(),
                limits,
            )
            .edges
            .is_empty()
        );
        assert_eq!(
            PackageAnalyzer::rust_lsp_macro_reference_edges(
                &publication,
                &[RustLspMacroReference {
                    lexical_companion: None,
                    ..explicit
                }],
                &producer(),
                limits,
            )
            .edges
            .len(),
            1
        );
    }
}
