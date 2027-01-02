//! Positive leaves and per-left-row operators, with ordinary solution modifiers retained.
use super::super::super::Checkpoint;
use super::super::row_query::{RowQuery, is_settled};
use crate::sparql::query::GraphQuery;
use oxrdf::{NamedNode, Variable};
use spargebra::algebra::{Expression, OrderExpression, QueryExpression};
use spargebra::query::{Query, SelectQuery};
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
        checkpoint
            .retain(2048 + query.query().to_string().len().saturating_mul(32))
            .ok()?;
        let mut output = query.query().clone();
        let mut distinct = false;
        let (template, core, columns) = match &mut output {
            Query::Select(select) if select.dataset.is_none() => {
                let mut columns = None;
                let slot = input(&mut select.expression, &mut columns, &mut distinct)?;
                let core = slot.clone();
                let columns = columns?;
                *slot = QueryExpression::Values {
                    variables: columns.clone(),
                    bindings: Vec::new(),
                };
                if !order_selected(&mut select.expression, &columns) {
                    return None;
                }
                let template = SelectQuery {
                    dataset: None,
                    expression: QueryExpression::Bgp {
                        patterns: Vec::new(),
                    },
                    base_iri: select.base_iri.clone(),
                };
                (template, core, columns)
            }
            Query::Ask(ask) if ask.dataset.is_none() => {
                let template = SelectQuery {
                    dataset: None,
                    expression: QueryExpression::Bgp {
                        patterns: Vec::new(),
                    },
                    base_iri: ask.base_iri.clone(),
                };
                // The parser projects all in-scope variables for ASK. Presence
                // depends only on the rows inside that outer projection.
                let core = match &ask.expression {
                    QueryExpression::Project { inner, .. } => inner.as_ref(),
                    other => other,
                };
                (template, core.clone(), Vec::new())
            }
            _ => return None,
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
            output: matches!(output, Query::Select(_)).then_some(output),
            distinct,
        })
    }

    pub(super) fn fill(&mut self, bindings: Vec<Vec<Option<spargebra::term::GroundTerm>>>) {
        if let Some(Query::Select(select)) = &mut self.output
            && let Some(QueryExpression::Values { bindings: held, .. }) =
                input(&mut select.expression, &mut None, &mut false)
        {
            *held = bindings;
        }
    }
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

fn order_selected(expr: &mut QueryExpression, columns: &[Variable]) -> bool {
    match expr {
        QueryExpression::OrderBy { inner, expression } => {
            if !expression.iter().all(|order| {
                let (OrderExpression::Asc(expr) | OrderExpression::Desc(expr)) = order;
                let mut selected = is_settled(expr);
                selected &= selected_variables(expr, columns);
                selected
            }) {
                return false;
            }
            expression.extend(
                columns
                    .iter()
                    .cloned()
                    .map(|variable| OrderExpression::Asc(Expression::Variable(variable))),
            );
            order_selected(inner, columns)
        }
        QueryExpression::Project { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Slice { inner, .. }
        | QueryExpression::Reduced { inner } => order_selected(inner, columns),
        _ => true,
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

fn selected_variables(expr: &Expression, columns: &[Variable]) -> bool {
    match expr {
        Expression::NamedNode(_) | Expression::Literal(_) => true,
        Expression::Variable(variable) | Expression::Bound(variable) => columns.contains(variable),
        Expression::And(a, b) | Expression::Or(a, b) => {
            selected_variables(a, columns) && selected_variables(b, columns)
        }
        Expression::In(value, args) => {
            selected_variables(value, columns)
                && args.iter().all(|arg| selected_variables(arg, columns))
        }
        Expression::If(a, b, c) => [a.as_ref(), b.as_ref(), c.as_ref()]
            .iter()
            .all(|arg| selected_variables(arg, columns)),
        Expression::Coalesce(args) | Expression::FunctionCall(_, args) => {
            args.iter().all(|arg| selected_variables(arg, columns))
        }
        Expression::Exists(_) => false,
    }
}
