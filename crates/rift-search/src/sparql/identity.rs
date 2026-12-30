//! Symbol IRI rewriting over admitted SPARQL algebra.

use oxrdf::NamedNode;
use rift_error::RiftError;
use spargebra::{
    Query,
    algebra::{
        AggregateExpression, Expression, OrderExpression, PropertyPathExpression, QueryExpression,
    },
    term::{GroundTerm, NamedNodePattern, TermPattern, TermTemplate},
};

/// Where a query names an IRI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// Any position whose IRI the query itself needs.
    Pattern,
    /// One alternative of a `VALUES` table or an `IN` list.
    List,
}

enum Visit<'a> {
    Pattern(&'a mut QueryExpression),
    Expression(&'a mut Expression),
    Term(&'a mut TermPattern),
    Template(&'a mut TermTemplate),
    Ground(&'a mut GroundTerm),
    Path(&'a mut PropertyPathExpression),
    Node(&'a mut NamedNode),
    Listed(&'a mut NamedNode),
    Name(&'a mut NamedNodePattern),
}

/// Replaces every symbol IRI of `query`, see [`rewrite_placed`].
pub(super) fn rewrite(
    query: &mut Query,
    mut replace: impl FnMut(&str) -> Result<String, RiftError>,
) -> Result<(), RiftError> {
    rewrite_placed(query, |iri, _| replace(iri))
}

/// Admission bounds this iterative walk. Aggregate implementations and literal values stay intact.
pub(super) fn rewrite_placed(
    query: &mut Query,
    mut replace: impl FnMut(&str, Place) -> Result<String, RiftError>,
) -> Result<(), RiftError> {
    let mut pending = Vec::new();
    let root = match query {
        Query::Select(query) => &mut query.expression,
        Query::Ask(query) => &mut query.expression,
        Query::Describe(query) => &mut query.pattern,
        Query::Construct(query) => {
            for triple in &mut query.template {
                pending.extend([
                    Visit::Template(&mut triple.subject),
                    Visit::Name(&mut triple.predicate),
                    Visit::Template(&mut triple.object),
                ]);
            }
            &mut query.expression
        }
    };
    pending.push(Visit::Pattern(root));
    while let Some(visit) = pending.pop() {
        match visit {
            Visit::Node(node) => replace_symbol(node, Place::Pattern, &mut replace)?,
            Visit::Listed(node) => replace_symbol(node, Place::List, &mut replace)?,
            Visit::Name(NamedNodePattern::NamedNode(node)) => pending.push(Visit::Node(node)),
            Visit::Name(NamedNodePattern::Variable(_)) => {}
            Visit::Term(term) => match term {
                TermPattern::NamedNode(node) => pending.push(Visit::Node(node)),
                TermPattern::Triple(triple) => pending.extend([
                    Visit::Term(&mut triple.subject),
                    Visit::Name(&mut triple.predicate),
                    Visit::Term(&mut triple.object),
                ]),
                TermPattern::Literal(_) | TermPattern::Variable(_) => {}
            },
            Visit::Template(term) => match term {
                TermTemplate::NamedNode(node) => pending.push(Visit::Node(node)),
                TermTemplate::Triple(triple) => pending.extend([
                    Visit::Template(&mut triple.subject),
                    Visit::Name(&mut triple.predicate),
                    Visit::Template(&mut triple.object),
                ]),
                TermTemplate::Literal(_)
                | TermTemplate::Variable(_)
                | TermTemplate::BlankNode(_) => {}
            },
            Visit::Ground(term) => match term {
                GroundTerm::NamedNode(node) => pending.push(Visit::Listed(node)),
                GroundTerm::Triple(triple) => pending.extend([
                    Visit::Node(&mut triple.subject),
                    Visit::Node(&mut triple.predicate),
                    Visit::Ground(&mut triple.object),
                ]),
                GroundTerm::Literal(_) => {}
            },
            Visit::Path(path) => match path {
                PropertyPathExpression::Link(node) => pending.push(Visit::Node(node)),
                PropertyPathExpression::Inv(inner)
                | PropertyPathExpression::ZeroOrMorePath(inner)
                | PropertyPathExpression::OneOrMorePath(inner)
                | PropertyPathExpression::ZeroOrOnePath(inner) => pending.push(Visit::Path(inner)),
                PropertyPathExpression::Seq(left, right)
                | PropertyPathExpression::Alt(left, right) => {
                    pending.extend([Visit::Path(left), Visit::Path(right)]);
                }
                PropertyPathExpression::Nps(nodes) => {
                    pending.extend(nodes.iter_mut().map(Visit::Node));
                }
            },
            Visit::Expression(expression) => match expression {
                Expression::NamedNode(node) => pending.push(Visit::Node(node)),
                Expression::Or(left, right) | Expression::And(left, right) => {
                    pending.extend([Visit::Expression(left), Visit::Expression(right)]);
                }
                Expression::In(first, rest) => {
                    pending.push(Visit::Expression(first));
                    pending.extend(rest.iter_mut().map(|listed| match listed {
                        Expression::NamedNode(node) => Visit::Listed(node),
                        other => Visit::Expression(other),
                    }));
                }
                Expression::If(test, yes, no) => pending.extend([
                    Visit::Expression(test),
                    Visit::Expression(yes),
                    Visit::Expression(no),
                ]),
                Expression::Coalesce(expressions) => {
                    pending.extend(expressions.iter_mut().map(Visit::Expression));
                }
                Expression::FunctionCall(name, expressions) => {
                    pending.push(Visit::Node(name));
                    pending.extend(expressions.iter_mut().map(Visit::Expression));
                }
                Expression::Exists(pattern) => pending.push(Visit::Pattern(pattern)),
                Expression::Bound(_) | Expression::Variable(_) | Expression::Literal(_) => {}
            },
            Visit::Pattern(pattern) => pattern_children(pattern, &mut pending),
        }
    }
    Ok(())
}

fn replace_symbol(
    node: &mut NamedNode,
    place: Place,
    replace: &mut impl FnMut(&str, Place) -> Result<String, RiftError>,
) -> Result<(), RiftError> {
    if node.as_str().starts_with("rift://symbol/") {
        *node = NamedNode::new_unchecked(replace(node.as_str(), place)?);
    }
    Ok(())
}

fn pattern_children<'a>(pattern: &'a mut QueryExpression, pending: &mut Vec<Visit<'a>>) {
    match pattern {
        QueryExpression::Bgp { patterns } => {
            for triple in patterns {
                pending.extend([
                    Visit::Term(&mut triple.subject),
                    Visit::Name(&mut triple.predicate),
                    Visit::Term(&mut triple.object),
                ]);
            }
        }
        QueryExpression::Path {
            subject,
            path,
            object,
        } => pending.extend([Visit::Term(subject), Visit::Path(path), Visit::Term(object)]),
        QueryExpression::Join { left, right }
        | QueryExpression::Union { left, right }
        | QueryExpression::Minus { left, right } => {
            pending.extend([Visit::Pattern(left), Visit::Pattern(right)]);
        }
        QueryExpression::LeftJoin {
            left,
            right,
            expression,
        } => {
            pending.extend([Visit::Pattern(left), Visit::Pattern(right)]);
            pending.extend(expression.iter_mut().map(Visit::Expression));
        }
        QueryExpression::Filter { expr, inner } => {
            pending.extend([Visit::Expression(expr), Visit::Pattern(inner)]);
        }
        QueryExpression::Extend {
            expression, inner, ..
        } => pending.extend([Visit::Expression(expression), Visit::Pattern(inner)]),
        QueryExpression::Graph { name, inner } | QueryExpression::Service { name, inner, .. } => {
            pending.extend([Visit::Name(name), Visit::Pattern(inner)]);
        }
        QueryExpression::Project { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Reduced { inner }
        | QueryExpression::Slice { inner, .. } => pending.push(Visit::Pattern(inner)),
        QueryExpression::Values { bindings, .. } => {
            pending.extend(bindings.iter_mut().flatten().flatten().map(Visit::Ground));
        }
        QueryExpression::OrderBy { inner, expression } => {
            pending.push(Visit::Pattern(inner));
            for OrderExpression::Asc(expr) | OrderExpression::Desc(expr) in expression {
                pending.push(Visit::Expression(expr));
            }
        }
        QueryExpression::Group {
            inner, aggregates, ..
        } => {
            pending.push(Visit::Pattern(inner));
            for (_, aggregate) in aggregates {
                if let AggregateExpression::FunctionCall { name, expr, .. } = aggregate {
                    pending.extend([Visit::Node(name), Visit::Expression(expr)]);
                }
            }
        }
    }
}
