//! Right inputs are visited per left row and released before the next left row.
use super::super::super::{Checkpoint, Failure};
use super::super::aggregate::counter::{Support, support_bytes};
use super::super::{
    checked,
    facts::{ChosenFacts, EveryCandidate, Matched},
    row_query::{RowQuery, branch_variable},
};
use super::plan::{Pattern, Predicate};
use super::support;
use oxrdf::{Literal, Term, Variable};
use spareval::{CancellationToken, QueryEvaluator, QueryResults};
use spargebra::algebra::{Expression, QueryExpression};
use spargebra::query::{Query, SelectQuery};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

type Values = BTreeMap<Variable, Term>;
pub(in crate::sparql::evaluation::row_choices) struct Row {
    pub(in crate::sparql::evaluation::row_choices) data: Values,
    pub(in crate::sparql::evaluation::row_choices) support: Support,
}
struct Truth {
    yes: Support,
    no: Support,
}
type Visitor<'a> = dyn FnMut(Row) -> Result<bool, Failure> + 'a;

pub(in crate::sparql::evaluation::row_choices) struct Run<'a> {
    pub(in crate::sparql::evaluation::row_choices) dataset:
        &'a crate::sparql::dataset::GraphDataset,
    pub(in crate::sparql::evaluation::row_choices) facts: Arc<ChosenFacts>,
    pub(in crate::sparql::evaluation::row_choices) evaluator: &'a QueryEvaluator,
    pub(in crate::sparql::evaluation::row_choices) token: &'a CancellationToken,
    pub(in crate::sparql::evaluation::row_choices) checkpoint: &'a Checkpoint<'a>,
    pub(in crate::sparql::evaluation::row_choices) template: &'a SelectQuery,
    pub(in crate::sparql::evaluation::row_choices) choice_width: usize,
}

impl Run<'_> {
    pub(in crate::sparql::evaluation::row_choices) fn walk(
        &self,
        pattern: &Pattern,
        initial: &Values,
        probe: &Values,
        emit: &mut Visitor<'_>,
    ) -> Result<bool, Failure> {
        self.checkpoint.observe()?;
        match pattern {
            Pattern::Positive(rows, required) => {
                self.positive(rows, required, initial, probe, emit)
            }
            Pattern::Filter(inner, predicate) => self.walk(inner, initial, probe, &mut |row| {
                let yes = self.truth(predicate, &row.data, &row.support)?.yes;
                if yes.is_empty() {
                    Ok(true)
                } else {
                    emit(Row {
                        data: row.data,
                        support: yes,
                    })
                }
            }),
            Pattern::Join(left, right) => self.walk(left, initial, &Values::new(), &mut |left| {
                self.walk(right, initial, &left.data, &mut |right| {
                    let Some(data) = merged(&left.data, &right.data, self.checkpoint)? else {
                        return Ok(true);
                    };
                    let held =
                        support::meet(&left.support, &right.support, &self.facts, self.checkpoint)?;
                    if held.is_empty() {
                        Ok(true)
                    } else {
                        emit(Row {
                            data,
                            support: held,
                        })
                    }
                })
            }),
            Pattern::Optional(left, right, predicate) => {
                self.optional(left, right, predicate, initial, emit)
            }
            Pattern::Minus(left, right) => self.minus(left, right, initial, emit),
        }
    }

    fn positive_evaluator(&self, rows: &RowQuery, initial: &Values) -> QueryEvaluator {
        let evaluator = rows
            .checks
            .iter()
            .fold(self.evaluator.clone(), |held, check| {
                checked(held, &self.facts, check, self.token)
            });
        // EXISTS supplies outer bindings after planning, just like scalar filters.
        // A probe, in contrast, only restricts variables the pattern already binds.
        if initial
            .keys()
            .any(|variable| rows.variables.contains(variable))
        {
            evaluator.without_optimizations()
        } else {
            evaluator
        }
    }

    fn positive(
        &self,
        rows: &RowQuery,
        required: &BTreeSet<Variable>,
        initial: &Values,
        probe: &Values,
        emit: &mut Visitor<'_>,
    ) -> Result<bool, Failure> {
        let _probe = self.checkpoint.budget.scope();
        let patterns = rows.branches.iter().map(Vec::len).sum::<usize>();
        self.checkpoint.scratch(
            self.facts
                .choices_max
                .saturating_mul(patterns)
                .saturating_mul(self.choice_width)
                .saturating_mul(256),
        )?;
        let evaluator = self.positive_evaluator(rows, initial);
        let mut prepared = evaluator.prepare(&rows.query);
        for (variable, term) in initial {
            if rows.variables.contains(variable) {
                prepared = prepared.substitute_variable(variable.clone(), term.clone());
            }
        }
        for (variable, term) in probe {
            if required.contains(variable) && !initial.contains_key(variable) {
                prepared = prepared.substitute_variable(variable.clone(), term.clone());
            }
        }
        let QueryResults::Solutions(solutions) = prepared
            .execute(self.every())
            .map_err(Failure::Evaluation)?
        else {
            return Err(super::super::aggregate::invalid(
                "query did not return solutions",
            ));
        };
        let patterns = rows
            .branches
            .iter()
            .map(|branch| Matched::all(branch, solutions.variables()))
            .collect::<Vec<_>>();
        for solution in solutions {
            let _row = self.checkpoint.budget.scope();
            self.checkpoint.observe()?;
            let solution = solution.map_err(Failure::Evaluation)?;
            let branch = solution.get(branch_variable()).and_then(|term| match term {
                Term::Literal(number) => number.value().parse::<usize>().ok(),
                _ => None,
            });
            let Some(patterns) = branch.and_then(|number| patterns.get(number)) else {
                return Err(super::super::aggregate::invalid(
                    "query branch is unavailable",
                ));
            };
            let choices = self
                .facts
                .choices(patterns, |position| {
                    solution.values().get(position)?.as_ref()
                })
                .ok_or_else(super::super::stopped)?;
            if choices.is_empty() {
                continue;
            }
            let bytes = rows
                .variables
                .iter()
                .filter_map(|variable| {
                    solution.get(variable).map(|term| {
                        2048 + variable.as_str().len()
                            + super::super::super::term_bytes(term.as_ref())
                    })
                })
                .fold(0usize, usize::saturating_add);
            self.checkpoint
                .scratch(bytes.saturating_add(support_bytes(&choices)))?;
            let data = rows
                .variables
                .iter()
                .filter_map(|variable| {
                    solution
                        .get(variable)
                        .map(|term| (variable.clone(), term.clone()))
                })
                .collect();
            if !emit(Row {
                data,
                support: choices,
            })? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn optional(
        &self,
        left: &Pattern,
        right: &Pattern,
        predicate: &Predicate,
        initial: &Values,
        emit: &mut Visitor<'_>,
    ) -> Result<bool, Failure> {
        self.walk(left, initial, &Values::new(), &mut |left| {
            self.checkpoint.scratch(support_bytes(&left.support))?;
            let mut remaining = left.support.clone();
            let completed = self.walk(right, initial, &left.data, &mut |right| {
                let Some(data) = merged(&left.data, &right.data, self.checkpoint)? else {
                    return Ok(true);
                };
                let held =
                    support::meet(&left.support, &right.support, &self.facts, self.checkpoint)?;
                let row = Row {
                    data,
                    support: held,
                };
                let yes = self.truth(predicate, &row.data, &row.support)?.yes;
                if yes.is_empty() {
                    return Ok(true);
                }
                remaining = support::subtract(&remaining, &yes, &self.facts, self.checkpoint)?;
                emit(Row {
                    data: row.data,
                    support: yes,
                })
            })?;
            if !completed {
                return Ok(false);
            }
            if remaining.is_empty() {
                Ok(true)
            } else {
                emit(Row {
                    data: left.data,
                    support: remaining,
                })
            }
        })
    }

    fn minus(
        &self,
        left: &Pattern,
        right: &Pattern,
        initial: &Values,
        emit: &mut Visitor<'_>,
    ) -> Result<bool, Failure> {
        self.walk(left, initial, &Values::new(), &mut |left| {
            self.checkpoint.scratch(support_bytes(&left.support))?;
            let mut remaining = left.support.clone();
            self.walk(right, initial, &left.data, &mut |right| {
                if left
                    .data
                    .keys()
                    .any(|variable| right.data.contains_key(variable))
                    && compatible(&left.data, &right.data)
                {
                    remaining = support::subtract(
                        &remaining,
                        &right.support,
                        &self.facts,
                        self.checkpoint,
                    )?;
                }
                Ok(!remaining.is_empty())
            })?;
            if remaining.is_empty() {
                Ok(true)
            } else {
                emit(Row {
                    data: left.data,
                    support: remaining,
                })
            }
        })
    }

    fn truth(
        &self,
        predicate: &Predicate,
        values: &Values,
        choices: &Support,
    ) -> Result<Truth, Failure> {
        self.checkpoint.observe()?;
        if choices.is_empty() {
            return Ok(Truth {
                yes: Support::new(),
                no: Support::new(),
            });
        }
        match predicate {
            Predicate::Exists(pattern) => {
                self.checkpoint.scratch(support_bytes(choices))?;
                let mut remaining = choices.clone();
                self.walk(pattern, values, &Values::new(), &mut |right| {
                    remaining = support::subtract(
                        &remaining,
                        &right.support,
                        &self.facts,
                        self.checkpoint,
                    )?;
                    Ok(!remaining.is_empty())
                })?;
                Ok(Truth {
                    yes: support::subtract(choices, &remaining, &self.facts, self.checkpoint)?,
                    no: remaining,
                })
            }
            Predicate::Not(inner) => {
                let truth = self.truth(inner, values, choices)?;
                Ok(Truth {
                    yes: truth.no,
                    no: truth.yes,
                })
            }
            Predicate::And(a, b) => {
                let a = self.truth(a, values, choices)?;
                let domain = support::subtract(choices, &a.no, &self.facts, self.checkpoint)?;
                let b = self.truth(b, values, &domain)?;
                Ok(Truth {
                    yes: support::meet(&a.yes, &b.yes, &self.facts, self.checkpoint)?,
                    no: support::union(a.no, b.no, &self.facts, self.checkpoint)?,
                })
            }
            Predicate::Or(a, b) => {
                let a = self.truth(a, values, choices)?;
                let domain = support::subtract(choices, &a.yes, &self.facts, self.checkpoint)?;
                let b = self.truth(b, values, &domain)?;
                Ok(Truth {
                    yes: support::union(a.yes, b.yes, &self.facts, self.checkpoint)?,
                    no: support::meet(&a.no, &b.no, &self.facts, self.checkpoint)?,
                })
            }
            Predicate::Value(expression) => {
                self.checkpoint.scratch(support_bytes(choices))?;
                match self.scalar(expression, values)? {
                    Some(true) => Ok(Truth {
                        yes: choices.clone(),
                        no: Support::new(),
                    }),
                    Some(false) => Ok(Truth {
                        yes: Support::new(),
                        no: choices.clone(),
                    }),
                    None => Ok(Truth {
                        yes: Support::new(),
                        no: Support::new(),
                    }),
                }
            }
        }
    }

    pub(in crate::sparql::evaluation::row_choices) fn scalar(
        &self,
        expression: &Expression,
        values: &Values,
    ) -> Result<Option<bool>, Failure> {
        let variable = Variable::new_unchecked("predicate value");
        let mut select = self.template.clone();
        select.expression = QueryExpression::Project {
            inner: Box::new(QueryExpression::Extend {
                inner: Box::new(QueryExpression::Bgp {
                    patterns: Vec::new(),
                }),
                variable: variable.clone(),
                expression: Expression::If(
                    Box::new(expression.clone()),
                    Box::new(Expression::Literal(Literal::from(true))),
                    Box::new(Expression::Literal(Literal::from(false))),
                ),
            }),
            variables: values.keys().cloned().chain([variable.clone()]).collect(),
        };
        let query = Query::Select(select);
        // The joined variables arrive through substitutions after planning.
        // Folding BOUND against the empty input would discard those bindings.
        let evaluator = self.evaluator.clone().without_optimizations();
        let mut prepared = evaluator.prepare(&query);
        for (variable, term) in values {
            prepared = prepared.substitute_variable(variable.clone(), term.clone());
        }
        let QueryResults::Solutions(mut rows) = prepared
            .execute(self.every())
            .map_err(Failure::Evaluation)?
        else {
            return Ok(None);
        };
        let Some(row) = rows.next().transpose().map_err(Failure::Evaluation)? else {
            return Ok(None);
        };
        self.checkpoint.observe()?;
        Ok(row
            .get(&variable)
            .map(|term| matches!(term, Term::Literal(value) if *value.datatype() == oxrdf::vocab::xsd::BOOLEAN && value.value() == "true")))
    }

    fn every(&self) -> EveryCandidate<'_> {
        EveryCandidate {
            facts: self.dataset.triples(),
            graphs: &self.facts.graphs,
            token: self.token,
        }
    }
}

fn compatible(left: &Values, right: &Values) -> bool {
    left.iter()
        .all(|(variable, value)| right.get(variable).is_none_or(|held| held == value))
}

fn merged(
    left: &Values,
    right: &Values,
    checkpoint: &Checkpoint<'_>,
) -> Result<Option<Values>, Failure> {
    if !compatible(left, right) {
        return Ok(None);
    }
    let bytes = left
        .iter()
        .chain(right)
        .fold(0usize, |bytes, (variable, term)| {
            bytes.saturating_add(
                2048 + variable.as_str().len() + super::super::super::term_bytes(term.as_ref()),
            )
        });
    checkpoint.scratch(bytes)?;
    let mut both = left.clone();
    both.extend(
        right
            .iter()
            .map(|(variable, value)| (variable.clone(), value.clone())),
    );
    Ok(Some(both))
}
