//! Required facts for queries that need the complete local semantic inventory.

use std::collections::BTreeSet;

use oxrdf::NamedNode;
use oxrdf::vocab::rdf;
use rift_protocol::read::EdgeKind;
use spargebra::algebra::PropertyPathExpression;
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};

use super::symbols::{SymbolTerms, SymbolVariables};
use super::{GraphQuery, VOCABULARY_NAMESPACE, VocabularyClass, VocabularyProperty};

/// Physical occurrences and their additional evidence required by a query.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OccurrenceSelection {
    /// The query can inspect exact source bytes.
    pub source: bool,
    /// The query can inspect the canonical enclosing symbol.
    pub enclosing: bool,
}

/// Required type definitions and inheritance from semantic providers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TypeSelection {
    /// The query can inspect inferred type definitions.
    pub definitions: bool,
    /// The query can inspect class inheritance.
    pub extends: bool,
    /// The query can inspect interface implementations.
    pub implements: bool,
}

/// Resolved adjacency needed by a query over the selected domain.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SemanticAdjacency {
    /// The query can inspect call edges.
    pub calls: bool,
    /// The query can inspect type uses resolved at captured type positions.
    pub type_uses: bool,
    /// The query can inspect caller-to-target reference edges.
    pub references: bool,
    /// Inheritance and implementation operations selected by the query.
    pub heritage: SemanticHeritage,
}

/// Heritage kinds whose configured engine can add to captured facts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SemanticHeritage {
    /// The query can inspect inheritance edges.
    pub extends: bool,
    /// The query can inspect implementation edges.
    pub implements: bool,
}

/// Edge facts selected by a query.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SemanticEdges {
    /// The query can inspect direct edges between symbols.
    pub relations: bool,
    /// The query can inspect original edge records and their analysis.
    pub metadata: bool,
    /// Metadata predicates selected for reified ambiguous edges.
    pub reification: EdgeReification,
}

/// Metadata predicates a query can inspect on an RDF reifier.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EdgeReification(u16);

impl EdgeReification {
    /// Whether the query asks for no reified metadata.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(super) const fn includes(self, property: VocabularyProperty) -> bool {
        self.0 & Self::bit(property) != 0
    }

    pub(super) fn include(&mut self, name: &str) -> bool {
        use VocabularyProperty as Property;
        let property = match name {
            "targetContribution" => Property::TargetContribution,
            "targetRevision" => Property::TargetRevision,
            "validFrom" => Property::ValidFrom,
            "validTo" => Property::ValidTo,
            "occurrence" => Property::Occurrence,
            "derivation" => Property::Derivation,
            "provider" => Property::Provider,
            "confidence" => Property::Confidence,
            _ => return false,
        };
        self.0 |= Self::bit(property);
        true
    }

    pub(super) const fn with_reified_context(self, has_reifier: bool) -> Self {
        use VocabularyProperty as Property;
        let unambiguous = Self::bit(Property::TargetContribution)
            | Self::bit(Property::TargetRevision)
            | Self::bit(Property::ValidFrom)
            | Self::bit(Property::ValidTo);
        if has_reifier {
            self
        } else {
            Self(self.0 & unambiguous)
        }
    }

    pub(super) fn establishes_reified_context(name: &str) -> bool {
        matches!(
            name,
            "targetContribution" | "targetRevision" | "validFrom" | "validTo"
        )
    }

    const fn bit(property: VocabularyProperty) -> u16 {
        use VocabularyProperty as Property;
        match property {
            Property::TargetContribution => 1 << 0,
            Property::TargetRevision => 1 << 1,
            Property::ValidFrom => 1 << 2,
            Property::ValidTo => 1 << 3,
            Property::Occurrence => 1 << 4,
            Property::Derivation => 1 << 5,
            Property::Provider => 1 << 6,
            Property::Confidence => 1 << 7,
            _ => 0,
        }
    }
}

/// The semantic and physical facts needed from a complete selected domain.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SemanticInventory {
    /// The query can inspect complete captured symbol metadata.
    pub symbols: bool,
    /// The query selects symbols by their class, which every end of an edge has.
    pub symbol_class: bool,
    /// Edge facts the query can inspect.
    pub edges: SemanticEdges,
    /// Resolved edge kinds the query can inspect.
    pub adjacency: SemanticAdjacency,
    /// Embedded graph patterns require complete provider adjacency.
    pub complete_adjacency: bool,
    /// The query can inspect physical occurrences.
    pub occurrences: Option<OccurrenceSelection>,
}

impl GraphQuery {
    /// Finds semantic requirements of general SPARQL algebra when every code fact it
    /// can inspect is a symbol, an established edge, or a physical reference.
    #[must_use]
    pub fn semantic_inventory(&self) -> Option<SemanticInventory> {
        self.admission()
            .semantics
            .map(|mut requirements| {
                requirements.complete_adjacency = self.admission().embedded_patterns > 0;
                requirements.edges.reification = self.edge_reification();
                requirements
            })
            .filter(|requirements| {
                requirements.edges.relations
                    || requirements.edges.metadata
                    || !requirements.edges.reification.is_empty()
                    || requirements.adjacency.calls
                    || requirements.adjacency.references
                    || requirements.occurrences.is_some()
            })
    }

    /// The constant names that select every fact this query reads.
    ///
    /// A basic graph pattern is a conjunction. When it gives a constant name to one end of
    /// each edge, and reads the facts of those symbols and of the other ends alone, no fact of
    /// a symbol further away takes part in a solution of it, however the algebra around it
    /// combines the solutions. `None` when some pattern reads more than that.
    #[must_use]
    pub fn constant_names(&self) -> Option<&BTreeSet<String>> {
        self.named_selection().map(|selection| &selection.names)
    }

    fn named_selection(&self) -> Option<&NamedSelection> {
        let admission = self.admission();
        if admission.embedded_patterns > 0
            || admission.named_local
            || !admission.retrieval.is_empty()
        {
            return None;
        }
        admission.selection.as_ref()
    }

    /// Whether the only relations are calls with a literal name on both ends.
    /// Then no caller outside the selected names can supply an engine edge.
    #[must_use]
    pub fn names_both_ends_of_calls(&self) -> bool {
        self.named_selection()
            .is_some_and(|selection| selection.calls_only)
    }
}

/// Names sufficient to select the facts read by a pattern or query.
#[derive(Clone, Debug)]
pub(super) struct NamedSelection {
    pub(super) names: BTreeSet<String>,
    /// All relations are calls with literal names at both ends.
    pub(super) calls_only: bool,
}

/// The constant names of one basic graph pattern, when they select every fact it reads.
pub(super) fn constant_names(patterns: &[TriplePattern]) -> Option<NamedSelection> {
    let constant = |pattern: &TriplePattern| match &pattern.object {
        TermPattern::Literal(name) if property(pattern) == Some("name") => {
            Some(name.value().to_owned())
        }
        _ => None,
    };
    let named = |term: &TermPattern| {
        matches!(term, TermPattern::Variable(_))
            && patterns
                .iter()
                .any(|pattern| pattern.subject == *term && constant(pattern).is_some())
    };
    let relation = |pattern: &TriplePattern| {
        property(pattern).is_some_and(|name| SemanticInventory::default().include_relation(name))
    };
    // A symbol with a constant name, or the other end of an edge of one.
    let reached = |term: &TermPattern| {
        named(term)
            || matches!(term, TermPattern::Variable(_))
                && patterns.iter().filter(|edge| relation(edge)).any(|edge| {
                    edge.object == *term && named(&edge.subject)
                        || edge.subject == *term && named(&edge.object)
                })
    };
    let selected = |pattern: &TriplePattern| match property(pattern) {
        Some("name" | "kind" | "language" | "revision") => reached(&pattern.subject),
        Some(_) => relation(pattern) && (named(&pattern.subject) || named(&pattern.object)),
        None => class(pattern) == Some("Symbol") && reached(&pattern.subject),
    };
    patterns.iter().all(selected).then(|| {
        let calls_only = patterns.iter().all(|pattern| {
            !relation(pattern)
                || (property(pattern) == Some("calls")
                    && named(&pattern.subject)
                    && named(&pattern.object))
        });
        NamedSelection {
            names: patterns.iter().filter_map(constant).collect(),
            calls_only,
        }
    })
}

impl SemanticInventory {
    /// The kinds of the captured uses the query can inspect, or `None` when it can inspect
    /// every kind. A query whose only edges are calls sees no use of another kind.
    #[must_use]
    pub fn edge_kinds(&self) -> Option<&'static [EdgeKind]> {
        const CALLS: &[EdgeKind] = &[EdgeKind::Calls];
        let others = self.edges.relations
            || self.edges.metadata
            || !self.edges.reification.is_empty()
            || self.adjacency.references
            || self.occurrences.is_some()
            || self.symbol_class;
        (self.adjacency.calls && !others).then_some(CALLS)
    }

    /// Adds what one basic graph pattern reads. `bound` holds the variables that the algebra
    /// around it binds to symbols.
    ///
    /// # Errors
    /// The pattern no inventory answers, as a refusal names it.
    pub(super) fn include_patterns(
        &mut self,
        patterns: &[TriplePattern],
        bound: &SymbolVariables,
        needs_reifier: &mut bool,
    ) -> Result<(), String> {
        let symbols = SymbolTerms::within(patterns, bound);
        for pattern in patterns {
            let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
                return Err(unserved(pattern));
            };
            let subject = &pattern.subject;
            let name = predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE);
            if *predicate == rdf::REIFIES {
                self.edges.relations = true;
                if let TermPattern::Triple(reified) = &pattern.object
                    && let Some(relation) = property(reified)
                {
                    self.include_relation(relation);
                }
                continue;
            }
            if name.is_some_and(|name| self.include_relation(name)) {
                continue;
            }
            match name {
                Some("packageNamespace") => {}
                None if class(pattern) == Some("Namespace") => {}
                Some("name" | "revision") => self.symbols = true,
                Some(
                    "provider" | "from" | "to" | "kind" | "kinds" | "derivation" | "confidence"
                    | "occurrence",
                ) if edge(patterns, subject) => {
                    self.edges.metadata = true;
                }
                None if class(pattern) == Some("Edge") => self.edges.metadata = true,
                Some(name) if self.edges.reification.include(name) => {
                    *needs_reifier |= !EdgeReification::establishes_reified_context(name);
                    self.edges.relations = true;
                }
                Some("usages") => {
                    self.occurrences.get_or_insert_default();
                }
                Some("kind" | "language") if symbols.contains(subject) => self.symbols = true,
                Some("source" | "of" | "kind" | "range") if occurrence(patterns, subject) => {
                    let usage = self.occurrences.get_or_insert_default();
                    usage.source |= name == Some("source");
                    usage.enclosing |= name == Some("of");
                }
                Some("start" | "end" | "unit")
                    if patterns.iter().any(|other| {
                        other.object == *subject
                            && property(other) == Some("range")
                            && occurrence(patterns, &other.subject)
                    }) =>
                {
                    self.occurrences.get_or_insert_default();
                }
                Some("start" | "end" | "unit") => *needs_reifier = true,
                None if class(pattern) == Some("Symbol") => {
                    self.symbols = true;
                    self.symbol_class = true;
                }
                None if class(pattern) == Some("Occurrence") => {
                    self.occurrences.get_or_insert_default();
                }
                _ => return Err(unserved(pattern)),
            }
        }
        Ok(())
    }

    fn include_relation(&mut self, name: &str) -> bool {
        match name {
            "calls" => self.adjacency.calls = true,
            "references" => self.adjacency.references = true,
            "hasType" => {
                self.edges.relations = true;
                self.adjacency.type_uses = true;
            }
            "extends" => {
                self.edges.relations = true;
                self.adjacency.heritage.extends = true;
            }
            "implements" => {
                self.edges.relations = true;
                self.adjacency.heritage.implements = true;
            }
            "imports" | "aliases" | "declares" | "contains" | "overrides" | "reads" | "writes" => {
                self.edges.relations = true;
            }
            _ => return false,
        }
        true
    }

    /// Adds what one property path reads.
    ///
    /// # Errors
    /// The step no inventory answers, as a refusal names it.
    pub(super) fn include_path(&mut self, path: &PropertyPathExpression) -> Result<(), String> {
        let mut pending = vec![path];
        while let Some(path) = pending.pop() {
            match path {
                PropertyPathExpression::Link(predicate) => {
                    match predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE) {
                        Some("packageNamespace") => {}
                        Some(name) if self.include_relation(name) => {}
                        Some("usages") => {
                            self.occurrences.get_or_insert_default();
                        }
                        _ => return Err(format!("{} in a property path", named(predicate))),
                    }
                }
                PropertyPathExpression::Inv(path) | PropertyPathExpression::OneOrMorePath(path) => {
                    pending.push(path);
                }
                PropertyPathExpression::Seq(left, right)
                | PropertyPathExpression::Alt(left, right) => {
                    pending.extend([left.as_ref(), right.as_ref()]);
                }
                path => {
                    return Err(format!(
                        "the property path `{}` over all symbols",
                        written(path)
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Names what `pattern` reads that no inventory answers.
fn unserved(pattern: &TriplePattern) -> String {
    let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
        return format!(
            "a variable as the property, `{}`; write the property, such as `:calls`",
            written(&pattern.predicate)
        );
    };
    let subject = written(&pattern.subject);
    if *predicate == rdf::TYPE {
        return match (class(pattern), &pattern.object) {
            (Some(name), _) if VocabularyClass::named(name).is_some() => {
                format!("the class `:{name}` in this combination of patterns")
            }
            (Some(name), _) => format!("the unknown class `:{}`", written(name)),
            (None, TermPattern::Variable(_)) => {
                format!(
                    "a variable as the class of `{subject}`; write the class, such as `:Symbol`"
                )
            }
            (None, class) => format!("the unknown class `{}`", written(class)),
        };
    }
    match property(pattern).and_then(VocabularyProperty::named) {
        Some(VocabularyProperty::Kind | VocabularyProperty::Language) => format!(
            "{} of `{subject}`, which can be more than a symbol; add its class, such as \
             `{subject} a :Symbol`",
            named(predicate)
        ),
        // An edge record lists its kinds in a field beside the vocabulary.
        None if property(pattern) != Some("kinds") => {
            format!("the unknown property {}", named(predicate))
        }
        _ => format!("{} in this combination of patterns", named(predicate)),
    }
}

/// A property as a query writes it.
fn named(predicate: &NamedNode) -> String {
    match predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE) {
        Some(name) => format!("`:{}`", written(name)),
        None => format!("`{}`", written(predicate)),
    }
}

/// The start of `part`, a part of the query that a refusal repeats.
pub(super) fn written(part: &(impl std::fmt::Display + ?Sized)) -> String {
    rift_core::excerpt(&part.to_string())
}

fn edge(patterns: &[TriplePattern], term: &TermPattern) -> bool {
    patterns
        .iter()
        .any(|pattern| pattern.subject == *term && class(pattern) == Some("Edge"))
}

fn occurrence(patterns: &[TriplePattern], term: &TermPattern) -> bool {
    patterns.iter().any(|pattern| {
        (pattern.subject == *term && class(pattern) == Some("Occurrence"))
            || (pattern.object == *term && property(pattern) == Some("usages"))
    })
}

fn property(pattern: &TriplePattern) -> Option<&str> {
    let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
        return None;
    };
    predicate.as_str().strip_prefix(VOCABULARY_NAMESPACE)
}

fn class(pattern: &TriplePattern) -> Option<&str> {
    if !matches!(&pattern.predicate, NamedNodePattern::NamedNode(predicate) if predicate.as_str() == rdf::TYPE.as_str())
    {
        return None;
    }
    let TermPattern::NamedNode(class) = &pattern.object else {
        return None;
    };
    class.as_str().strip_prefix(VOCABULARY_NAMESPACE)
}
