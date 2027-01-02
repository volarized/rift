//! Positive leaves and per-left-row operators, with ordinary solution modifiers retained.
use super::super::super::Checkpoint;
use super::super::row_query::{RowQuery, is_settled};
use crate::sparql::query::GraphQuery;
use oxrdf::{NamedNode, Variable};
use spargebra::algebra::{Expression, OrderExpression, QueryExpression};
use spargebra::query::{Query, SelectQuery};
use spargebra::term::{NamedNodePattern, TermTemplate, TripleTemplate};
use spargebra::vocab::sparql;
use std::collections::{BTreeSet, HashSet};

pub(in crate::sparql::evaluation::row_choices) enum Predicate {
    Exists(Box<Pattern>),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Value(Expression),
}

pub(in crate::sparql::evaluation::row_choices) enum Pattern {
    Positive(Box<RowQuery>, BTreeSet<Variable>),
    Join(Box<Self>, Box<Self>),
    Filter(Box<Self>, Predicate),
    Optional(Box<Self>, Box<Self>, Predicate),
    Minus(Box<Self>, Box<Self>),
}

pub(super) struct Plan {
    pub(super) pattern: Pattern,
    pub(super) columns: Vec<Variable>,
    pub(super) template: SelectQuery,
    pub(super) output: Option<Query>,
    pub(super) distinct: bool,
}

impl Plan {
    pub(super) fn of(
        query: &GraphQuery,
        choosing: &HashSet<NamedNode>,
        checkpoint: &Checkpoint<'_>,
    ) -> Option<Self> {
        if !query.is_exact() || query.names_local_graph() {
            return None;
        }
        // Measure the algebra directly. A sliced DESCRIBE of a constant can
        // project no variables from a nonempty scope, which SPARQL's SELECT
        // syntax cannot render.
        checkpoint
            .retain(2048 + query.query().to_sse().len().saturating_mul(32))
            .ok()?;
        let mut output = query.query().clone();
        if output.dataset().is_some() {
            return None;
        }
        let template = SelectQuery {
            dataset: None,
            expression: QueryExpression::Bgp {
                patterns: Vec::new(),
            },
            base_iri: output.base_iri().cloned(),
        };
        let mut distinct = false;
        let (core, columns, output) = if let Query::Ask(ask) = &output {
            // Presence depends only on the rows inside the outer projection.
            let core = match &ask.expression {
                QueryExpression::Project { inner, .. } => inner.as_ref(),
                other => other,
            };
            (core.clone(), Vec::new(), None)
        } else {
            let used = match &output {
                Query::Construct(construct) => {
                    let (variables, blanks) = template_variables(&construct.template);
                    distinct = !blanks;
                    Some(variables)
                }
                Query::Describe(_) => {
                    distinct = true;
                    None
                }
                _ => None,
            };
            let graph = matches!(output, Query::Construct(_) | Query::Describe(_));
            let expression = projection(&mut output)?;
            if graph {
                remove_unused_graph_order(expression);
            }
            // Each template blank node is fresh per solution. A slice also
            // counts solutions before the graph merges duplicate triples.
            distinct &= !matches!(expression, QueryExpression::Slice { .. });
            let mut columns = None;
            let slot = input(expression, &mut columns, &mut distinct)?;
            let mut columns = columns?;
            if let Some(used) = used {
                columns.retain(|variable| used.contains(variable));
            }
            let core = std::mem::replace(
                slot,
                QueryExpression::Values {
                    variables: Vec::new(),
                    bindings: Vec::new(),
                },
            );
            if !prepare_values(expression, &mut columns, graph) {
                return None;
            }
            (core, columns, Some(output))
        };
        let mut scope = columns.clone();
        core.on_in_scope_variable(|variable| {
            if !scope.contains(variable) {
                scope.push(variable.clone());
            }
        });
        let pattern = Pattern::of(&core, &template, &scope, choosing, checkpoint)?;
        Some(Self {
            pattern,
            columns,
            template,
            output,
            distinct,
        })
    }

    pub(super) fn fill(&mut self, bindings: Vec<Vec<Option<spargebra::term::GroundTerm>>>) {
        if let Some(expression) = self.output.as_mut().and_then(projection)
            && let Some(QueryExpression::Values { bindings: held, .. }) =
                input(expression, &mut None, &mut false)
        {
            *held = bindings;
        }
    }
}

/// DESCRIBE adds constant targets outside the projection. Leave those
/// bindings in place when replacing the WHERE matches with proven rows.
fn projection(query: &mut Query) -> Option<&mut QueryExpression> {
    match query {
        Query::Select(select) => Some(&mut select.expression),
        Query::Construct(construct) => Some(&mut construct.expression),
        Query::Describe(describe) => {
            let mut pattern = &mut describe.pattern;
            while let QueryExpression::Extend {
                inner,
                expression: Expression::NamedNode(_),
                ..
            } = pattern
            {
                pattern = inner;
            }
            Some(pattern)
        }
        Query::Ask(_) => None,
    }
}

/// A graph is a set of triples. Without a slice, sorting its input cannot
/// change the graph, and hidden sort keys need not agree across candidates.
/// Only remove the outer sort, leaving subqueries and their slices alone.
fn remove_unused_graph_order(expression: &mut QueryExpression) {
    if let QueryExpression::Slice {
        inner,
        offset: 0,
        limit: None,
    } = expression
    {
        *expression = *std::mem::take(inner);
    }
    if let QueryExpression::Project { inner, .. } = expression
        && let QueryExpression::OrderBy {
            inner: unsorted, ..
        } = inner.as_mut()
    {
        *inner = std::mem::take(unsorted);
    }
}

/// CONSTRUCT projects every WHERE variable, but only template variables
/// can distinguish output triples, including embedded triples.
fn template_variables(template: &[TripleTemplate]) -> (BTreeSet<Variable>, bool) {
    let mut variables = BTreeSet::new();
    let mut blanks = false;
    let mut pending = template.iter().collect::<Vec<_>>();
    while let Some(triple) = pending.pop() {
        if let NamedNodePattern::Variable(variable) = &triple.predicate {
            variables.insert(variable.clone());
        }
        for term in [&triple.subject, &triple.object] {
            match term {
                TermTemplate::Variable(variable) => {
                    variables.insert(variable.clone());
                }
                TermTemplate::BlankNode(_) => blanks = true,
                TermTemplate::Triple(nested) => pending.push(nested),
                TermTemplate::NamedNode(_) | TermTemplate::Literal(_) => {}
            }
        }
    }
    (variables, blanks)
}

impl Pattern {
    pub(in crate::sparql::evaluation::row_choices) fn of(
        expr: &QueryExpression,
        template: &SelectQuery,
        scope: &[Variable],
        choosing: &HashSet<NamedNode>,
        checkpoint: &Checkpoint<'_>,
    ) -> Option<Self> {
        checkpoint
            .retain(2048 + expr.to_string().len().saturating_mul(32))
            .ok()?;
        let mut select = template.clone();
        let mut columns = scope.to_vec();
        expr.on_in_scope_variable(|variable| {
            if !columns.contains(variable) {
                columns.push(variable.clone());
            }
        });
        select.expression = QueryExpression::Project {
            inner: Box::new(expr.clone()),
            variables: columns.clone(),
        };
        if let Some(rows) = RowQuery::select(select, choosing, (0, None)) {
            return Some(Self::Positive(Box::new(rows), required(expr)));
        }
        let child = |expr: &QueryExpression| {
            Self::of(expr, template, &columns, choosing, checkpoint).map(Box::new)
        };
        Some(match expr {
            QueryExpression::Join { left, right } => Self::Join(child(left)?, child(right)?),
            QueryExpression::Filter { inner, expr } => Self::Filter(
                child(inner)?,
                Predicate::of(expr, template, &columns, choosing, checkpoint)?,
            ),
            QueryExpression::LeftJoin {
                left,
                right,
                expression,
            } => Self::Optional(
                child(left)?,
                child(right)?,
                match expression {
                    Some(expr) => Predicate::of(expr, template, &columns, choosing, checkpoint)?,
                    None => Predicate::Value(Expression::Literal(oxrdf::Literal::from(true))),
                },
            ),
            QueryExpression::Minus { left, right } => Self::Minus(child(left)?, child(right)?),
            _ => return None,
        })
    }
}

impl Predicate {
    fn of(
        expr: &Expression,
        template: &SelectQuery,
        scope: &[Variable],
        choosing: &HashSet<NamedNode>,
        checkpoint: &Checkpoint<'_>,
    ) -> Option<Self> {
        checkpoint.observe().ok()?;
        let child =
            |expr: &Expression| Self::of(expr, template, scope, choosing, checkpoint).map(Box::new);
        Some(match expr {
            Expression::Exists(pattern) => Self::Exists(Box::new(Pattern::of(
                pattern, template, scope, choosing, checkpoint,
            )?)),
            Expression::And(a, b) => Self::And(child(a)?, child(b)?),
            Expression::Or(a, b) => Self::Or(child(a)?, child(b)?),
            Expression::FunctionCall(name, args) if *name == sparql::LOGICAL_NOT => {
                let [arg] = args.as_slice() else {
                    return None;
                };
                Self::Not(child(arg)?)
            }
            expr if is_settled(expr) => Self::Value(expr.clone()),
            _ => return None,
        })
    }
}

fn input<'a>(
    mut expr: &'a mut QueryExpression,
    columns: &mut Option<Vec<Variable>>,
    distinct: &mut bool,
) -> Option<&'a mut QueryExpression> {
    loop {
        expr = match expr {
            QueryExpression::Project { inner, variables } => {
                if columns.is_some() {
                    return None;
                }
                *columns = Some(variables.clone());
                inner
            }
            QueryExpression::Distinct { inner } => {
                *distinct = true;
                inner
            }
            QueryExpression::Slice { inner, .. }
            | QueryExpression::Reduced { inner }
            | QueryExpression::OrderBy { inner, .. } => inner,
            _ => return Some(expr),
        };
    }
}

/// Graph templates and DESCRIBE targets may omit a variable that still
/// determines which solutions enter a slice. Keep it through the sort.
fn prepare_values(expr: &mut QueryExpression, columns: &mut Vec<Variable>, graph: bool) -> bool {
    match expr {
        QueryExpression::OrderBy { inner, expression } => {
            if !expression.iter().all(|order| {
                let (OrderExpression::Asc(expr) | OrderExpression::Desc(expr)) = order;
                is_settled(expr)
                    && order_variables(expr, &mut |variable| {
                        if columns.contains(variable) {
                            return true;
                        }
                        if graph {
                            columns.push(variable.clone());
                        }
                        graph
                    })
            }) {
                return false;
            }
            expression.extend(
                columns
                    .iter()
                    .cloned()
                    .map(|variable| OrderExpression::Asc(Expression::Variable(variable))),
            );
            prepare_values(inner, columns, graph)
        }
        QueryExpression::Project { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Slice { inner, .. }
        | QueryExpression::Reduced { inner } => prepare_values(inner, columns, graph),
        QueryExpression::Values { variables, .. } => {
            variables.clone_from(columns);
            true
        }
        _ => false,
    }
}

fn required(expr: &QueryExpression) -> BTreeSet<Variable> {
    match expr {
        QueryExpression::Bgp { .. } => {
            let mut bound = BTreeSet::new();
            expr.on_in_scope_variable(|variable| {
                bound.insert(variable.clone());
            });
            bound
        }
        QueryExpression::Join { left, right } => &required(left) | &required(right),
        QueryExpression::Union { left, right } => &required(left) & &required(right),
        QueryExpression::Filter { inner, .. } | QueryExpression::Extend { inner, .. } => {
            required(inner)
        }
        QueryExpression::Values {
            variables,
            bindings,
        } => variables
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                bindings
                    .iter()
                    .all(|row| row.get(*index).is_some_and(Option::is_some))
            })
            .map(|(_, variable)| variable.clone())
            .collect(),
        _ => BTreeSet::new(),
    }
}

fn order_variables(expr: &Expression, keep: &mut impl FnMut(&Variable) -> bool) -> bool {
    match expr {
        Expression::NamedNode(_) | Expression::Literal(_) => true,
        Expression::Variable(variable) | Expression::Bound(variable) => keep(variable),
        Expression::And(a, b) | Expression::Or(a, b) => {
            order_variables(a, keep) && order_variables(b, keep)
        }
        Expression::In(value, args) => {
            order_variables(value, keep) && args.iter().all(|arg| order_variables(arg, keep))
        }
        Expression::If(a, b, c) => [a.as_ref(), b.as_ref(), c.as_ref()]
            .iter()
            .all(|arg| order_variables(arg, keep)),
        Expression::Coalesce(args) | Expression::FunctionCall(_, args) => {
            args.iter().all(|arg| order_variables(arg, keep))
        }
        Expression::Exists(_) => false,
    }
}
