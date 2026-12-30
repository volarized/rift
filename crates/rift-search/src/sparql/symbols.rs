//! Which terms of a query only a symbol can match.
//!
//! `:kind`, `:language` and `:revision` describe symbols and other resources. A pattern that
//! reads one reads symbols when another pattern of the same solution leaves its subject no
//! other resource: it states the class, uses a property that only symbols have, or gives the
//! address of a symbol.

use std::collections::{BTreeMap, BTreeSet};

use oxrdf::vocab::{rdf, xsd};
use oxrdf::{Literal, Variable};
use rift_protocol::identity::SymbolAddress;
use spargebra::algebra::{Expression, PropertyPathExpression, QueryExpression};
use spargebra::term::{GroundTerm, NamedNodePattern, TermPattern, TriplePattern};
use spargebra::vocab::sparql;

use super::vocabulary::{
    PropertyDefinition, VOCABULARY_NAMESPACE, VocabularyClass, VocabularyProperty,
    VocabularyResource, VocabularyValue,
};

/// The symbol a hit of a retrieval service names.
const HIT_SYMBOL: &str = "symbol";

/// What every solution binds a variable to, as far as the algebra shows it.
#[derive(Clone, Debug, Default)]
pub(super) struct SymbolVariables {
    /// Variables bound to a symbol.
    symbols: BTreeSet<Variable>,
    /// Variables whose values are confined to these symbol addresses.
    addresses: BTreeMap<Variable, BTreeSet<String>>,
    /// Variables bound to a symbol that has one of these names.
    named: BTreeMap<Variable, BTreeSet<String>>,
    /// Variables bound to one of these strings.
    strings: BTreeMap<Variable, BTreeSet<String>>,
    /// The variable that holds the name of a symbol variable.
    name_of: BTreeMap<Variable, Variable>,
}

impl SymbolVariables {
    /// Adds what `other` shows of the same solutions.
    pub(super) fn join(mut self, other: &Self) -> Self {
        self.symbols.extend(other.symbols.iter().cloned());
        for (own, others) in [
            (&mut self.addresses, &other.addresses),
            (&mut self.named, &other.named),
            (&mut self.strings, &other.strings),
        ] {
            for (variable, values) in others {
                own.entry(variable.clone())
                    .and_modify(|held| {
                        if values.len() < held.len() {
                            held.clone_from(values);
                        }
                    })
                    .or_insert_with(|| values.clone());
            }
        }
        for (symbol, name) in &other.name_of {
            self.name_of.insert(symbol.clone(), name.clone());
        }
        for (symbol, name) in &self.name_of {
            if let Some(names) = self.strings.get(name) {
                self.named
                    .entry(symbol.clone())
                    .or_insert_with(|| names.clone());
            }
        }
        self
    }

    /// Keeps what holds of the solutions of both, as a union of patterns yields either.
    fn either(mut self, other: &Self) -> Self {
        self.symbols
            .retain(|variable| other.symbols.contains(variable));
        for (own, others) in [
            (&mut self.addresses, &other.addresses),
            (&mut self.named, &other.named),
            (&mut self.strings, &other.strings),
        ] {
            own.retain(|variable, values| {
                others.get(variable).is_some_and(|more| {
                    values.extend(more.iter().cloned());
                    true
                })
            });
        }
        self.name_of
            .retain(|symbol, name| other.name_of.get(symbol) == Some(name));
        self
    }

    /// What is known of the variables that `variables` lists.
    pub(super) fn among(&self, variables: &[Variable]) -> Self {
        self.keeping(|variable| variables.contains(variable))
    }

    /// What is known of all variables but `variable`.
    pub(super) fn without(&self, variable: &Variable) -> Self {
        self.keeping(|known| known != variable)
    }

    /// What is known of the variables that `keep` accepts.
    fn keeping(&self, keep: impl Fn(&Variable) -> bool) -> Self {
        let mut kept = self.clone();
        kept.symbols.retain(&keep);
        kept.addresses.retain(|variable, _| keep(variable));
        kept.named.retain(|variable, _| keep(variable));
        kept.strings.retain(|variable, _| keep(variable));
        kept.name_of
            .retain(|symbol, name| keep(symbol) && keep(name));
        kept
    }

    /// What a solution for which `condition` is true binds.
    pub(super) fn of_condition(condition: &Expression) -> Self {
        match condition {
            Expression::And(left, right) => {
                Self::of_condition(left).join(&Self::of_condition(right))
            }
            Expression::Or(left, right) => {
                Self::of_condition(left).either(&Self::of_condition(right))
            }
            Expression::In(value, values) => Self::one_of(value, values),
            Expression::FunctionCall(function, operands) if *function == sparql::EQUALS => {
                match operands.as_slice() {
                    [left @ Expression::Variable(_), right] => {
                        Self::one_of(left, std::slice::from_ref(right))
                    }
                    [left, right] => Self::one_of(right, std::slice::from_ref(left)),
                    _ => Self::default(),
                }
            }
            _ => Self::default(),
        }
    }

    fn one_of(value: &Expression, values: &[Expression]) -> Self {
        let mut found = Self::default();
        let Expression::Variable(variable) = value else {
            return found;
        };
        let strings = values
            .iter()
            .map(|value| match value {
                Expression::Literal(literal) => plain_string(literal),
                _ => None,
            })
            .collect::<Option<BTreeSet<_>>>();
        if let Some(strings) = strings {
            found.strings.insert(variable.clone(), strings);
        } else {
            found.listed_addresses(
                variable,
                values.iter().map(|value| match value {
                    Expression::NamedNode(iri) => Some(iri.as_str()),
                    _ => None,
                }),
            );
        }
        found
    }

    fn listed_addresses<'a>(
        &mut self,
        variable: &Variable,
        values: impl Iterator<Item = Option<&'a str>>,
    ) {
        let addresses = values
            .map(|value| {
                let iri = value?;
                SymbolAddress::parse(iri).ok()?;
                Some(iri.to_owned())
            })
            .collect::<Option<BTreeSet<_>>>();
        if let Some(addresses) = addresses {
            self.insert(variable);
            self.addresses.insert(variable.clone(), addresses);
        }
    }

    fn insert(&mut self, variable: &Variable) {
        self.symbols.insert(variable.clone());
    }

    fn contains(&self, variable: &Variable) -> bool {
        self.symbols.contains(variable)
    }
}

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
        const NONE: &SymbolVariables = &SymbolVariables {
            symbols: BTreeSet::new(),
            addresses: BTreeMap::new(),
            named: BTreeMap::new(),
            strings: BTreeMap::new(),
            name_of: BTreeMap::new(),
        };
        Self::within(patterns, NONE)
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

    /// The listed addresses suffice only when they cover every subject.
    pub(super) fn addresses(&self) -> Option<BTreeSet<String>> {
        let mut addresses = BTreeSet::new();
        for pattern in self.patterns {
            let TermPattern::Variable(variable) = &pattern.subject else {
                return None;
            };
            addresses.extend(self.bound.addresses.get(variable)?.iter().cloned());
        }
        Some(addresses)
    }

    /// Every name a symbol can have whose facts the patterns read, or `None` when they read
    /// the facts of a symbol of any name.
    pub(super) fn names(&self) -> Option<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for pattern in self.patterns {
            names.extend(self.names_of(&pattern.subject)?);
        }
        Some(names)
    }

    /// The names `term` can have, when the query states them.
    fn names_of(&self, term: &TermPattern) -> Option<BTreeSet<String>> {
        let TermPattern::Variable(variable) = term else {
            return None;
        };
        let stated = self.patterns.iter().filter(|pattern| {
            pattern.subject == *term
                && matches!(&pattern.predicate, NamedNodePattern::NamedNode(predicate)
                    if *predicate == VocabularyProperty::Name.iri())
        });
        stated
            .filter_map(|pattern| match &pattern.object {
                TermPattern::Literal(name) => plain_string(name).map(|name| BTreeSet::from([name])),
                TermPattern::Variable(name) => self.bound.strings.get(name).cloned(),
                _ => None,
            })
            .min_by_key(BTreeSet::len)
            .or_else(|| self.bound.named.get(variable).cloned())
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

/// What every solution of `expression` binds to a symbol, a name or a string.
///
/// Recurses once per level of the algebra, as the in-scope variable scan of a join does.
pub(super) fn bound_symbols(expression: &QueryExpression) -> SymbolVariables {
    match expression {
        QueryExpression::Bgp { patterns } => pattern_symbols(expression, patterns),
        QueryExpression::Path {
            subject,
            path,
            object,
        } => {
            let mut bound = SymbolVariables::default();
            let (start, end) = path_ends(path);
            for (term, symbol) in [(subject, start), (object, end)] {
                if let TermPattern::Variable(variable) = term
                    && symbol
                {
                    bound.insert(variable);
                }
            }
            bound
        }
        QueryExpression::Service { inner, .. } => hit_symbols(inner),
        QueryExpression::Join { left, right } => bound_symbols(left).join(&bound_symbols(right)),
        QueryExpression::Union { left, right } => bound_symbols(left).either(&bound_symbols(right)),
        QueryExpression::Filter { expr, inner } => {
            bound_symbols(inner).join(&SymbolVariables::of_condition(expr))
        }
        QueryExpression::Values {
            variables,
            bindings,
        } => listed_symbols(variables, bindings),
        QueryExpression::Extend {
            inner,
            variable,
            expression,
        } => {
            // The variable can have a value already in an `EXISTS`, and this one replaces it.
            let mut bound = bound_symbols(inner).without(variable);
            match expression {
                Expression::NamedNode(iri) if SymbolAddress::parse(iri.as_str()).is_ok() => {
                    bound.insert(variable);
                }
                Expression::Variable(source) if bound.contains(source) => bound.insert(variable),
                Expression::Literal(value) => {
                    if let Some(value) = plain_string(value) {
                        let value = BTreeSet::from([value]);
                        bound.strings.insert(variable.clone(), value);
                    }
                }
                _ => {}
            }
            bound
        }
        QueryExpression::Project { inner, variables }
        | QueryExpression::Group {
            inner, variables, ..
        } => bound_symbols(inner).among(variables),
        QueryExpression::LeftJoin { left: inner, .. }
        | QueryExpression::Minus { left: inner, .. }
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
    bound_symbols(inner).join(&outer.among(&bound_variables(inner)))
}

/// What is known of the variables of `pattern`, the pattern of an `EXISTS`, where `outer` is
/// known of the solution it is asked for.
///
/// The pattern starts from that solution, and a `BIND` in it replaces the value of a variable.
/// Nothing of `outer` holds for such a variable, wherever the pattern uses it.
pub(super) fn in_exists(pattern: &QueryExpression, outer: &SymbolVariables) -> SymbolVariables {
    let assigned = assigned_variables(pattern);
    outer.keeping(|variable| !assigned.contains(&variable))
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
            | QueryExpression::Slice { inner, .. }
            | QueryExpression::Service { inner, .. } => pending.push(inner),
            QueryExpression::Bgp { .. }
            | QueryExpression::Path { .. }
            | QueryExpression::Values { .. } => {}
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

/// The symbols of one basic graph pattern, `expression`, with the names it gives them.
fn pattern_symbols(expression: &QueryExpression, patterns: &[TriplePattern]) -> SymbolVariables {
    let symbols = SymbolTerms::of(patterns);
    let mut bound = SymbolVariables::default();
    expression.on_in_scope_variable(|variable| {
        let term = TermPattern::Variable(variable.clone());
        if symbols.contains(&term) {
            bound.insert(variable);
        }
        if let Some(names) = symbols.names_of(&term) {
            bound.named.insert(variable.clone(), names);
        }
    });
    for pattern in patterns {
        if let (
            TermPattern::Variable(symbol),
            NamedNodePattern::NamedNode(predicate),
            TermPattern::Variable(name),
        ) = (&pattern.subject, &pattern.predicate, &pattern.object)
            && *predicate == VocabularyProperty::Name.iri()
        {
            bound.name_of.insert(symbol.clone(), name.clone());
        }
    }
    bound
}

/// The columns of a `VALUES` table that hold addresses of symbols alone, or strings alone.
fn listed_symbols(variables: &[Variable], bindings: &[Vec<Option<GroundTerm>>]) -> SymbolVariables {
    let mut bound = SymbolVariables::default();
    for (column, variable) in variables.iter().enumerate() {
        let mut values = bindings.iter().map(|row| row.get(column)?.as_ref());
        bound.listed_addresses(
            variable,
            values.clone().map(|value| match value {
                Some(GroundTerm::NamedNode(iri)) => Some(iri.as_str()),
                _ => None,
            }),
        );
        let strings = values.try_fold(BTreeSet::new(), |mut strings, value| match value {
            Some(GroundTerm::Literal(value)) => {
                strings.insert(plain_string(value)?);
                Some(strings)
            }
            _ => None,
        });
        if let Some(strings) = strings {
            bound.strings.insert(variable.clone(), strings);
        }
    }
    bound
}

/// The text of a string without a language, the only form a symbol name has. Any other literal
/// states no name.
fn plain_string(literal: &Literal) -> Option<String> {
    (*literal.datatype() == xsd::STRING).then(|| literal.value().to_owned())
}

/// The variables that each hit of a retrieval service binds to its symbol. The other fields of
/// a hit describe several kinds of resource.
fn hit_symbols(mut service: &QueryExpression) -> SymbolVariables {
    let mut bound = SymbolVariables::default();
    loop {
        service = match service {
            QueryExpression::Bgp { patterns } => {
                for pattern in patterns {
                    if let (NamedNodePattern::NamedNode(field), TermPattern::Variable(symbol)) =
                        (&pattern.predicate, &pattern.object)
                        && field.as_str().strip_prefix(VOCABULARY_NAMESPACE) == Some(HIT_SYMBOL)
                    {
                        bound.insert(symbol);
                    }
                }
                return bound;
            }
            QueryExpression::LeftJoin { left: inner, .. }
            | QueryExpression::Filter { inner, .. }
            | QueryExpression::Extend { inner, .. } => inner,
            _ => return bound,
        };
    }
}
