//! Which terms of a query only a symbol can match.
//!
//! `:kind`, `:language` and `:revision` describe symbols and other resources. A pattern that
//! reads one reads symbols when another pattern of the same solution leaves its subject no
//! other resource: it states the class, uses a property that only symbols have, or gives the
//! address of a symbol.

use std::collections::BTreeSet;

use oxrdf::Variable;
use oxrdf::vocab::rdf;
use rift_protocol::identity::SymbolAddress;
use spargebra::algebra::{Expression, PropertyPathExpression, QueryExpression};
use spargebra::term::{GroundTerm, NamedNodePattern, TermPattern, TriplePattern};

use super::vocabulary::{
    PropertyDefinition, VOCABULARY_NAMESPACE, VocabularyClass, VocabularyProperty,
    VocabularyResource, VocabularyValue,
};

/// The symbol a hit of a retrieval service names.
const HIT_SYMBOL: &str = "symbol";

/// Variables that every solution binds to a symbol.
pub(super) type SymbolVariables = BTreeSet<Variable>;

static NO_VARIABLES: SymbolVariables = SymbolVariables::new();

/// The terms of one basic graph pattern that only a symbol can match.
#[derive(Clone, Copy)]
pub(super) struct SymbolTerms<'query> {
    patterns: &'query [TriplePattern],
    /// Variables that the algebra around the pattern binds to symbols.
    bound: &'query SymbolVariables,
}

impl<'query> SymbolTerms<'query> {
    /// The terms that `patterns` alone leave to symbols.
    pub(super) fn of(patterns: &'query [TriplePattern]) -> Self {
        Self::within(patterns, &NO_VARIABLES)
    }

    /// The terms that `patterns` leave to symbols where `bound` holds symbols already.
    pub(super) const fn within(
        patterns: &'query [TriplePattern],
        bound: &'query SymbolVariables,
    ) -> Self {
        Self { patterns, bound }
    }

    pub(super) fn contains(&self, term: &TermPattern) -> bool {
        match term {
            TermPattern::NamedNode(iri) => SymbolAddress::parse(iri.as_str()).is_ok(),
            TermPattern::Variable(variable) => {
                self.bound.contains(variable)
                    || self
                        .patterns
                        .iter()
                        .any(|pattern| takes_symbol(pattern, term))
            }
            TermPattern::Literal(_) | TermPattern::Triple(_) => false,
        }
    }
}

/// Whether `pattern` matches no solution in which `term` is anything but a symbol.
fn takes_symbol(mut pattern: &TriplePattern, term: &TermPattern) -> bool {
    loop {
        let NamedNodePattern::NamedNode(predicate) = &pattern.predicate else {
            return false;
        };
        if *predicate == rdf::REIFIES
            && let TermPattern::Triple(reified) = &pattern.object
        {
            pattern = reified;
            continue;
        }
        if *predicate == rdf::TYPE {
            return pattern.subject == *term
                && matches!(&pattern.object, TermPattern::NamedNode(class)
                    if *class == VocabularyClass::Symbol.iri());
        }
        let (from_symbol, to_symbol) = connects_symbols(predicate.as_str());
        return from_symbol && pattern.subject == *term || to_symbol && pattern.object == *term;
    }
}

/// Whether the property describes nothing but symbols, and whether it points at nothing else.
fn connects_symbols(predicate: &str) -> (bool, bool) {
    const SYMBOL: VocabularyResource = VocabularyResource::Class(VocabularyClass::Symbol);
    let Some(property) = predicate
        .strip_prefix(VOCABULARY_NAMESPACE)
        .and_then(VocabularyProperty::named)
    else {
        return (false, false);
    };
    let PropertyDefinition {
        subjects, object, ..
    } = property.definition();
    (
        subjects == [SYMBOL],
        object == VocabularyValue::Resource(SYMBOL),
    )
}

/// Whether `path` starts at symbols alone, and whether it ends at symbols alone. A path of no
/// step starts and ends at any resource.
fn path_ends(path: &PropertyPathExpression) -> (bool, bool) {
    match path {
        PropertyPathExpression::Link(predicate) => connects_symbols(predicate.as_str()),
        PropertyPathExpression::Inv(path) => {
            let (start, end) = path_ends(path);
            (end, start)
        }
        PropertyPathExpression::Seq(first, last) => (path_ends(first).0, path_ends(last).1),
        PropertyPathExpression::Alt(left, right) => {
            let (left, right) = (path_ends(left), path_ends(right));
            (left.0 && right.0, left.1 && right.1)
        }
        PropertyPathExpression::OneOrMorePath(path) => path_ends(path),
        PropertyPathExpression::ZeroOrMorePath(_)
        | PropertyPathExpression::ZeroOrOnePath(_)
        | PropertyPathExpression::Nps(_) => (false, false),
    }
}

/// The variables that every solution of `expression` binds to a symbol.
///
/// Recurses once per level of the algebra, as the in-scope variable scan of a join does.
pub(super) fn bound_symbols(expression: &QueryExpression) -> SymbolVariables {
    match expression {
        QueryExpression::Bgp { patterns } => {
            let symbols = SymbolTerms::of(patterns);
            let mut bound = SymbolVariables::new();
            expression.on_in_scope_variable(|variable| {
                if symbols.contains(&TermPattern::Variable(variable.clone())) {
                    bound.insert(variable.clone());
                }
            });
            bound
        }
        QueryExpression::Path {
            subject,
            path,
            object,
        } => {
            let (start, end) = path_ends(path);
            [(subject, start), (object, end)]
                .into_iter()
                .filter_map(|(term, symbol)| match term {
                    TermPattern::Variable(variable) if symbol => Some(variable.clone()),
                    _ => None,
                })
                .collect()
        }
        QueryExpression::Service { inner, .. } => hit_symbols(inner),
        QueryExpression::Join { left, right } => {
            let mut bound = bound_symbols(left);
            bound.extend(bound_symbols(right));
            bound
        }
        QueryExpression::Union { left, right } => {
            let mut bound = bound_symbols(left);
            let other = bound_symbols(right);
            bound.retain(|variable| other.contains(variable));
            bound
        }
        QueryExpression::Values {
            variables,
            bindings,
        } => variables
            .iter()
            .enumerate()
            .filter(|(column, _)| {
                bindings.iter().all(|row| {
                    matches!(&row[*column], Some(GroundTerm::NamedNode(iri))
                        if SymbolAddress::parse(iri.as_str()).is_ok())
                })
            })
            .map(|(_, variable)| variable.clone())
            .collect(),
        QueryExpression::Extend {
            inner,
            variable,
            expression,
        } => {
            let mut bound = bound_symbols(inner);
            if match expression {
                Expression::NamedNode(iri) => SymbolAddress::parse(iri.as_str()).is_ok(),
                Expression::Variable(source) => bound.contains(source),
                _ => false,
            } {
                bound.insert(variable.clone());
            }
            bound
        }
        QueryExpression::Project { inner, variables }
        | QueryExpression::Group {
            inner, variables, ..
        } => among(&bound_symbols(inner), variables),
        QueryExpression::LeftJoin { left: inner, .. }
        | QueryExpression::Minus { left: inner, .. }
        | QueryExpression::Filter { inner, .. }
        | QueryExpression::Graph { inner, .. }
        | QueryExpression::OrderBy { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Reduced { inner }
        | QueryExpression::Slice { inner, .. } => bound_symbols(inner),
    }
}

/// What is known of the variables of `inner` in a solution that counts, where `outer` is known
/// of every solution that counts.
///
/// Of a variable that `inner` can leave unbound, nothing of `outer` holds: a pattern beside it
/// can then bind the variable to any resource, and without that match the solution stays with
/// the variable unbound and joins with more.
pub(super) fn bound_within(inner: &QueryExpression, outer: &SymbolVariables) -> SymbolVariables {
    let mut bound = bound_symbols(inner);
    bound.extend(among(outer, &bound_variables(inner)));
    bound
}

/// What is known of the variables of `pattern`, the pattern of an `EXISTS`, where `outer` is
/// known of the solution it is asked for.
///
/// The pattern starts from that solution, and a `BIND` in it replaces the value of a variable.
/// Nothing of `outer` holds for such a variable, wherever the pattern uses it.
pub(super) fn in_exists(pattern: &QueryExpression, outer: &SymbolVariables) -> SymbolVariables {
    let assigned = assigned_variables(pattern);
    outer
        .iter()
        .filter(|variable| !assigned.contains(variable))
        .cloned()
        .collect()
}

/// The variables to which `pattern` gives a value by an expression or an aggregate.
fn assigned_variables(pattern: &QueryExpression) -> Vec<&Variable> {
    let mut assigned = Vec::new();
    let mut pending = vec![pattern];
    while let Some(pattern) = pending.pop() {
        match pattern {
            QueryExpression::Extend {
                inner, variable, ..
            } => {
                assigned.push(variable);
                pending.push(inner);
            }
            QueryExpression::Group {
                inner, aggregates, ..
            } => {
                assigned.extend(aggregates.iter().map(|(variable, _)| variable));
                pending.push(inner);
            }
            QueryExpression::Join { left, right }
            | QueryExpression::Union { left, right }
            | QueryExpression::Minus { left, right }
            | QueryExpression::LeftJoin { left, right, .. } => {
                pending.extend([left.as_ref(), right.as_ref()]);
            }
            QueryExpression::Filter { inner, .. }
            | QueryExpression::Project { inner, .. }
            | QueryExpression::Graph { inner, .. }
            | QueryExpression::OrderBy { inner, .. }
            | QueryExpression::Distinct { inner }
            | QueryExpression::Reduced { inner }
            | QueryExpression::Slice { inner, .. } => pending.push(inner),
            QueryExpression::Bgp { .. }
            | QueryExpression::Path { .. }
            | QueryExpression::Values { .. }
            | QueryExpression::Service { .. } => {}
        }
    }
    assigned
}

/// The variables that every solution of `expression` binds. The fields of a retrieval hit are
/// left out, because the hit itself states its symbol.
fn bound_variables(expression: &QueryExpression) -> Vec<Variable> {
    let mut bound = Vec::new();
    match expression {
        QueryExpression::Bgp { .. } | QueryExpression::Path { .. } => {
            expression.on_in_scope_variable(|variable| bound.push(variable.clone()));
        }
        QueryExpression::Service { .. } => {}
        QueryExpression::Join { left, right } => {
            bound = bound_variables(left);
            bound.extend(bound_variables(right));
        }
        QueryExpression::Union { left, right } => {
            bound = bound_variables(left);
            let other = bound_variables(right);
            bound.retain(|variable| other.contains(variable));
        }
        QueryExpression::Values {
            variables,
            bindings,
        } => {
            let listed = variables.iter().enumerate().filter(|(column, _)| {
                let mut values = bindings.iter().map(|row| row.get(*column));
                values.all(|value| value.is_some_and(Option::is_some))
            });
            bound.extend(listed.map(|(_, variable)| variable.clone()));
        }
        QueryExpression::Extend {
            inner,
            variable,
            expression,
        } => {
            bound = bound_variables(inner);
            if match expression {
                Expression::NamedNode(_) | Expression::Literal(_) => true,
                Expression::Variable(source) => bound.contains(source),
                _ => false,
            } {
                bound.push(variable.clone());
            }
        }
        QueryExpression::Project { inner, variables }
        | QueryExpression::Group {
            inner, variables, ..
        } => {
            bound = bound_variables(inner);
            bound.retain(|variable| variables.contains(variable));
        }
        QueryExpression::LeftJoin { left: inner, .. }
        | QueryExpression::Minus { left: inner, .. }
        | QueryExpression::Filter { inner, .. }
        | QueryExpression::Graph { inner, .. }
        | QueryExpression::OrderBy { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Reduced { inner }
        | QueryExpression::Slice { inner, .. } => bound = bound_variables(inner),
    }
    bound
}

/// The variables of `bound` that `variables` lists.
pub(super) fn among(bound: &SymbolVariables, variables: &[Variable]) -> SymbolVariables {
    variables
        .iter()
        .filter(|variable| bound.contains(*variable))
        .cloned()
        .collect()
}

/// The variables that each hit of a retrieval service binds to its symbol. The other fields of
/// a hit describe several kinds of resource.
fn hit_symbols(mut service: &QueryExpression) -> SymbolVariables {
    loop {
        service = match service {
            QueryExpression::Bgp { patterns } => {
                return patterns
                    .iter()
                    .filter_map(|pattern| match (&pattern.predicate, &pattern.object) {
                        (NamedNodePattern::NamedNode(field), TermPattern::Variable(symbol))
                            if field.as_str().strip_prefix(VOCABULARY_NAMESPACE)
                                == Some(HIT_SYMBOL) =>
                        {
                            Some(symbol.clone())
                        }
                        _ => None,
                    })
                    .collect();
            }
            QueryExpression::LeftJoin { left: inner, .. }
            | QueryExpression::Filter { inner, .. }
            | QueryExpression::Extend { inner, .. } => inner,
            _ => return SymbolVariables::new(),
        };
    }
}
