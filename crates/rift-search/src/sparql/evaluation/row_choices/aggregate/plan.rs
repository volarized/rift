//! COUNT inputs and the modifiers applied after their counters agree.

use super::super::{presence::plan::Pattern, row_query::is_settled};
use super::Checkpoint;
use crate::sparql::query::GraphQuery;
use oxrdf::{NamedNode, Variable};
use spargebra::algebra::{AggregateExpression, Expression, OrderExpression, QueryExpression};
use spargebra::query::{Query, SelectQuery};
use spargebra::vocab::sparql;
use std::collections::HashSet;

pub(super) struct Count {
    pub(super) expression: Option<Variable>,
    pub(super) distinct: bool,
}

pub(super) struct Plan {
    pub(super) input: Pattern,
    pub(super) template: SelectQuery,
    pub(super) columns: Vec<Variable>,
    pub(super) having: Option<Expression>,
    pub(super) results: Vec<Variable>,
    pub(super) groups: Vec<Variable>,
    pub(super) counts: Vec<Count>,
    pub(super) output: Query,
}

pub(super) fn has_group(query: &GraphQuery) -> bool {
    let Query::Select(mut select) = query.query().clone() else {
        return false;
    };
    matches!(
        slot(&mut select.expression),
        Some(QueryExpression::Group { .. })
    )
}

impl Plan {
    pub(super) fn of(
        query: &GraphQuery,
        choosing: &HashSet<NamedNode>,
        checkpoint: &Checkpoint<'_>,
    ) -> Option<Self> {
        if query.names_local_graph() {
            return None;
        }
        let Query::Select(mut select) = query.query().clone() else {
            return None;
        };
        if select.dataset.is_some() {
            return None;
        }
        let having = having(&select.expression).cloned();
        let slot = slot(&mut select.expression)?;
        let QueryExpression::Group {
            mut inner,
            variables,
            aggregates,
        } = slot.clone()
        else {
            return None;
        };
        let counts = aggregates
            .iter()
            .enumerate()
            .map(|(number, (_, aggregate))| match aggregate {
                AggregateExpression::CountSolutions { distinct } => Some(Count {
                    expression: None,
                    distinct: *distinct,
                }),
                AggregateExpression::FunctionCall {
                    name,
                    expr,
                    distinct,
                    ..
                } if *name == sparql::AGG_COUNT && is_settled(expr) => Some(Count {
                    expression: if let Expression::Variable(variable) = expr {
                        Some(variable.clone())
                    } else {
                        let variable = Variable::new_unchecked(format!("count argument {number}"));
                        let held = std::mem::replace(
                            &mut inner,
                            Box::new(QueryExpression::Bgp {
                                patterns: Vec::new(),
                            }),
                        );
                        *inner = QueryExpression::Extend {
                            inner: held,
                            variable: variable.clone(),
                            expression: expr.clone(),
                        };
                        Some(variable)
                    },
                    distinct: *distinct,
                }),
                AggregateExpression::FunctionCall { .. } => None,
            })
            .collect::<Option<Vec<_>>>()?;
        if counts.is_empty() {
            return None;
        }
        let mut columns = Vec::new();
        inner.on_in_scope_variable(|variable| {
            if !columns.contains(variable) {
                columns.push(variable.clone());
            }
        });
        let template = SelectQuery {
            dataset: None,
            expression: QueryExpression::Bgp {
                patterns: Vec::new(),
            },
            base_iri: select.base_iri.clone(),
        };
        let input = Pattern::of(&inner, &template, &columns, choosing, checkpoint)?;
        let results = aggregates
            .iter()
            .map(|(variable, _)| variable.clone())
            .collect();
        *slot = QueryExpression::Values {
            variables: variables
                .iter()
                .cloned()
                .chain(aggregates.into_iter().map(|(variable, _)| variable))
                .collect(),
            bindings: Vec::new(),
        };
        settle_order(&mut select.expression, &variables);
        Some(Self {
            input,
            template,
            columns,
            having,
            results,
            groups: variables,
            counts,
            output: Query::Select(select),
        })
    }

    /// Only a direct projection can discard a variable used exclusively
    /// in HAVING. An ordering or assignment may still read it.
    pub(super) fn hidden(&self, variable: &Variable) -> bool {
        let Query::Select(select) = &self.output else {
            return false;
        };
        let mut expression = &select.expression;
        loop {
            expression = match expression {
                QueryExpression::Distinct { inner }
                | QueryExpression::Reduced { inner }
                | QueryExpression::Slice { inner, .. } => inner,
                QueryExpression::Project { variables, inner } => {
                    return !variables.contains(variable)
                        && matches!(inner.as_ref(), QueryExpression::Filter{inner,..} if matches!(inner.as_ref(), QueryExpression::Values{..}));
                }
                _ => return false,
            };
        }
    }

    pub(super) fn fill(&mut self, bindings: Vec<Vec<Option<spargebra::term::GroundTerm>>>) {
        let Query::Select(select) = &mut self.output else {
            return;
        };
        if let Some(QueryExpression::Values { bindings: held, .. }) = slot(&mut select.expression) {
            *held = bindings;
        }
    }
}

// Only a filter directly over the group is HAVING.
fn having(mut expression: &QueryExpression) -> Option<&Expression> {
    loop {
        expression = match expression {
            QueryExpression::Project { inner, .. }
            | QueryExpression::Distinct { inner }
            | QueryExpression::Reduced { inner }
            | QueryExpression::Slice { inner, .. }
            | QueryExpression::OrderBy { inner, .. }
            | QueryExpression::Extend { inner, .. } => inner,
            QueryExpression::Filter { inner, expr }
                if matches!(inner.as_ref(), QueryExpression::Group { .. }) =>
            {
                return Some(expr);
            }
            _ => return None,
        };
    }
}

fn slot(mut expression: &mut QueryExpression) -> Option<&mut QueryExpression> {
    loop {
        expression = match expression {
            QueryExpression::Group { .. } | QueryExpression::Values { .. } => {
                return Some(expression);
            }
            QueryExpression::Project { inner, .. }
            | QueryExpression::Distinct { inner }
            | QueryExpression::Reduced { inner }
            | QueryExpression::Slice { inner, .. } => inner,
            QueryExpression::OrderBy { inner, expression }
                if expression.iter().all(|order| match order {
                    OrderExpression::Asc(expr) | OrderExpression::Desc(expr) => is_settled(expr),
                }) =>
            {
                inner
            }
            QueryExpression::Filter { inner, expr } if is_settled(expr) => inner,
            QueryExpression::Extend {
                inner, expression, ..
            } if is_settled(expression) => inner,
            _ => return None,
        };
    }
}

/// Group keys decide ties, including the ones a slice would otherwise leave unspecified.
fn settle_order(expression: &mut QueryExpression, groups: &[Variable]) {
    match expression {
        QueryExpression::OrderBy { inner, expression } => {
            expression.extend(
                groups
                    .iter()
                    .cloned()
                    .map(|variable| OrderExpression::Asc(Expression::Variable(variable))),
            );
            settle_order(inner, groups);
        }
        QueryExpression::Project { inner, .. }
        | QueryExpression::Distinct { inner }
        | QueryExpression::Reduced { inner }
        | QueryExpression::Slice { inner, .. }
        | QueryExpression::Filter { inner, .. }
        | QueryExpression::Extend { inner, .. } => settle_order(inner, groups),
        _ => {}
    }
}
