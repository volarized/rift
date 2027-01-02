//! A `SELECT` of plain patterns, rewritten so that each solution tells which triples it matched.

use std::collections::{BTreeSet, HashSet};

use oxrdf::{Literal, NamedNode, Variable};
use spargebra::algebra::{Expression, OrderExpression, QueryExpression};
use spargebra::query::{Query, SelectQuery};
use spargebra::term::{NamedNodePattern, TermPattern, TriplePattern};
use spargebra::vocab::sparql;
use sparopt::Optimizer;
use sparopt::algebra::QueryExpression as Planned;

use crate::sparql::query::GraphQuery;

/// IRI prefix of the function that checks one join, followed by its index.
const CHECK_PREFIX: &str = "urn:rift:query:candidates:";
/// Functions whose value changes from one evaluation or one call to the next.
const UNSETTLED_FUNCTIONS: [NamedNode; 5] = [
    sparql::BNODE,
    sparql::NOW,
    sparql::RAND,
    sparql::STRUUID,
    sparql::UUID,
];

/// The join of some patterns, checked as soon as the evaluator has made it.
pub(super) struct JoinCheck {
    /// The function that checks it.
    pub(super) name: NamedNode,
    /// The variables whose values the function takes, in order.
    pub(super) arguments: Vec<Variable>,
    /// The patterns joined so far.
    pub(super) patterns: Vec<TriplePattern>,
}

/// One evaluation that binds every variable its patterns match, without the outer slice and
/// `DISTINCT`: those apply to the rows that stand under some choice of candidates.
pub(super) struct RowQuery {
    pub(super) query: Query,
    /// The variables of a row, in order.
    pub(super) variables: Vec<Variable>,
    pub(super) distinct: bool,
    pub(super) offset: u64,
    pub(super) limit: Option<u64>,
    /// The patterns of each branch of the outer `UNION`; one entry without a `UNION`.
    pub(super) branches: Vec<Vec<TriplePattern>>,
    pub(super) checks: Vec<JoinCheck>,
}

impl RowQuery {
    /// Rewrites `query`, or returns `None` for a form this evaluation does not cover: one that
    /// must hold in every resolution, a nested `SELECT`, a path that can't be written as joined
    /// patterns, a triple term, a `UNION` joined with something else, a function such as
    /// `RAND()`, or one with the name of a check. Joins are checked where two patterns have a
    /// predicate in `choosing`, whose facts depend on a candidate.
    pub(super) fn of(query: &GraphQuery, choosing: &HashSet<NamedNode>) -> Option<Self> {
        if query.is_exact() || query.names_local_graph() {
            return None;
        }
        let (Query::Select(select), offset, limit) = query.unsliced() else {
            return None;
        };
        Self::select(select, choosing, (offset, limit))
    }

    pub(super) fn select(
        mut select: SelectQuery,
        choosing: &HashSet<NamedNode>,
        (offset, limit): (u64, Option<u64>),
    ) -> Option<Self> {
        if select.dataset.is_some() {
            return None;
        }
        let (projection, distinct) = match select.expression {
            QueryExpression::Distinct { inner } => (*inner, true),
            projection => (projection, false),
        };
        let QueryExpression::Project { inner, variables } = projection else {
            return None;
        };
        let mut rewriting = Rewriting {
            choosing,
            branches: Vec::new(),
            checks: Vec::new(),
        };
        let inner = rewriting.split(*inner)?;
        let mut columns = variables.clone();
        for variable in rewriting.branches.iter().flat_map(|held| bound(held)) {
            if !columns.contains(&variable) {
                columns.push(variable);
            }
        }
        columns.push(branch_variable());
        select.expression = QueryExpression::Project {
            inner: Box::new(inner),
            variables: columns,
        };
        Some(Self {
            query: Query::Select(select),
            variables,
            distinct,
            offset,
            limit,
            branches: rewriting.branches,
            checks: rewriting.checks,
        })
    }
}

/// The variable that holds the number of the branch a solution comes from. The space keeps it
/// apart from every variable a query can write.
pub(super) fn branch_variable() -> Variable {
    Variable::new_unchecked("matched branch")
}

struct Rewriting<'a> {
    choosing: &'a HashSet<NamedNode>,
    branches: Vec<Vec<TriplePattern>>,
    checks: Vec<JoinCheck>,
}

impl Rewriting<'_> {
    /// Rewrites each branch of the unions at the top of `expression`.
    fn split(&mut self, expression: QueryExpression) -> Option<QueryExpression> {
        Some(match expression {
            QueryExpression::Union { left, right } => QueryExpression::Union {
                left: Box::new(self.split(*left)?),
                right: Box::new(self.split(*right)?),
            },
            QueryExpression::OrderBy { inner, expression } => {
                let settled = expression.iter().all(|order| match order {
                    OrderExpression::Asc(value) | OrderExpression::Desc(value) => is_settled(value),
                });
                QueryExpression::OrderBy {
                    inner: Box::new(self.split(settled.then_some(*inner)?)?),
                    expression,
                }
            }
            QueryExpression::Filter { expr, inner } if unites(&inner) => QueryExpression::Filter {
                inner: Box::new(self.split(is_settled(&expr).then_some(*inner)?)?),
                expr,
            },
            QueryExpression::Extend {
                inner,
                variable,
                expression,
            } if unites(&inner) => QueryExpression::Extend {
                inner: Box::new(self.split(is_settled(&expression).then_some(*inner)?)?),
                variable,
                expression,
            },
            branch => self.branch(branch)?,
        })
    }

    /// Numbers one branch and checks each of its joins. The optimizer moves a check to the
    /// first place that binds its variables, which is the join it was made for.
    fn branch(&mut self, branch: QueryExpression) -> Option<QueryExpression> {
        let mut patterns = Vec::new();
        collect_patterns(&branch, &mut patterns)?;
        let planned = Optimizer::optimize_query_expression((&branch).into());
        let mut joins = Vec::new();
        self.collect_joins(&planned, &patterns, &mut joins);
        let mut checked = branch;
        for join in joins {
            let patterns: Vec<_> = join.iter().map(|index| patterns[*index].clone()).collect();
            let check = JoinCheck {
                name: NamedNode::new_unchecked(format!("{CHECK_PREFIX}{}", self.checks.len())),
                arguments: bound(&patterns),
                patterns,
            };
            let arguments = check.arguments.iter().cloned();
            checked = QueryExpression::Filter {
                expr: Expression::FunctionCall(
                    check.name.clone(),
                    arguments.map(Expression::Variable).collect(),
                ),
                inner: Box::new(checked),
            };
            self.checks.push(check);
        }
        let number = Literal::from(self.branches.len() as u64);
        self.branches.push(patterns);
        Some(QueryExpression::Extend {
            inner: Box::new(checked),
            variable: branch_variable(),
            expression: Expression::Literal(number),
        })
    }

    /// The patterns below `planned` whose facts can depend on a candidate. `joins` receives
    /// what each join holds, inner ones first.
    ///
    /// The optimizer is built without `sep-0006`, so every join is a `Join`. With that feature
    /// it also makes lateral joins, which this would leave unchecked: the rows stay the same,
    /// but nothing bounds the matches such a join holds.
    fn collect_joins(
        &self,
        planned: &Planned,
        patterns: &[TriplePattern],
        joins: &mut Vec<BTreeSet<usize>>,
    ) -> BTreeSet<usize> {
        match planned {
            Planned::QuadPattern {
                subject,
                predicate,
                object,
                graph_name: None,
            } => patterns
                .iter()
                .position(|pattern| {
                    pattern.subject == *subject
                        && pattern.predicate == *predicate
                        && pattern.object == *object
                })
                .filter(|_| match predicate {
                    NamedNodePattern::NamedNode(predicate) => self.choosing.contains(predicate),
                    NamedNodePattern::Variable(_) => true,
                })
                .into_iter()
                .collect(),
            Planned::Join { left, right, .. } => {
                let left = self.collect_joins(left, patterns, joins);
                let right = self.collect_joins(right, patterns, joins);
                let both = &left | &right;
                if !left.is_empty() && !right.is_empty() && both.len() > 1 {
                    joins.push(both.clone());
                }
                both
            }
            Planned::Filter { inner, .. } | Planned::Extend { inner, .. } => {
                self.collect_joins(inner, patterns, joins)
            }
            _ => BTreeSet::new(),
        }
    }
}

/// Adds every triple pattern a solution of `expression` matches, or returns `None` for a form
/// whose solutions don't name them all. The facts of a service hold under every candidate.
fn collect_patterns(expression: &QueryExpression, patterns: &mut Vec<TriplePattern>) -> Option<()> {
    let is_triple = |term: &TermPattern| matches!(term, TermPattern::Triple(_));
    match expression {
        QueryExpression::Bgp { patterns: held }
            if !held
                .iter()
                .any(|pattern| is_triple(&pattern.subject) || is_triple(&pattern.object)) =>
        {
            patterns.extend_from_slice(held);
            Some(())
        }
        QueryExpression::Join { left, right } => {
            collect_patterns(left, patterns)?;
            collect_patterns(right, patterns)
        }
        QueryExpression::Filter { expr, inner } if is_settled(expr) => {
            collect_patterns(inner, patterns)
        }
        QueryExpression::Extend {
            inner, expression, ..
        } if is_settled(expression) => collect_patterns(inner, patterns),
        QueryExpression::Values { .. } => Some(()),
        QueryExpression::Graph {
            name: NamedNodePattern::NamedNode(_),
            inner,
        } => collect_patterns(inner, &mut Vec::new()),
        _ => None,
    }
}

/// Whether a `UNION` is reached through filters and assignments alone.
fn unites(mut expression: &QueryExpression) -> bool {
    loop {
        expression = match expression {
            QueryExpression::Union { .. } => return true,
            QueryExpression::Filter { inner, .. } | QueryExpression::Extend { inner, .. } => inner,
            _ => return false,
        };
    }
}

/// Whether `expression` has one value for the same variables, however often it is computed.
pub(super) fn is_settled(expression: &Expression) -> bool {
    let mut pending = vec![expression];
    while let Some(expression) = pending.pop() {
        match expression {
            Expression::NamedNode(_)
            | Expression::Literal(_)
            | Expression::Variable(_)
            | Expression::Bound(_) => {}
            Expression::Or(left, right) | Expression::And(left, right) => {
                pending.extend([left.as_ref(), right.as_ref()]);
            }
            Expression::In(value, list) => {
                pending.push(value);
                pending.extend(list);
            }
            Expression::Exists(_) => return false,
            Expression::If(condition, then, otherwise) => {
                pending.extend([condition.as_ref(), then.as_ref(), otherwise.as_ref()]);
            }
            Expression::Coalesce(values) => pending.extend(values),
            Expression::FunctionCall(name, arguments) => {
                if UNSETTLED_FUNCTIONS.contains(name) || name.as_str().starts_with(CHECK_PREFIX) {
                    return false;
                }
                pending.extend(arguments);
            }
        }
    }
    true
}

/// The variables `patterns` bind, each once.
fn bound(patterns: &[TriplePattern]) -> Vec<Variable> {
    let mut variables = Vec::new();
    for pattern in patterns {
        let predicate = match &pattern.predicate {
            NamedNodePattern::Variable(variable) => Some(variable),
            NamedNodePattern::NamedNode(_) => None,
        };
        let [subject, object] = [&pattern.subject, &pattern.object].map(|term| match term {
            TermPattern::Variable(variable) => Some(variable),
            _ => None,
        });
        for variable in [subject, predicate, object].into_iter().flatten() {
            if !variables.contains(variable) {
                variables.push(variable.clone());
            }
        }
    }
    variables
}

#[cfg(test)]
mod tests;
