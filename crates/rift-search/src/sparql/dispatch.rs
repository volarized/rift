//! Translation of an anchored query to the accepted project's local identity.

use oxrdf::NamedNode;
use rift_error::{RiftError, errors};
use rift_protocol::read::SymbolAddress;
use spargebra::Query;
use spargebra::algebra::{AggregateExpression, Expression, OrderExpression, QueryExpression};
use spargebra::term::{TermPattern, TriplePattern};

use super::{GraphQuery, SymbolSelection, query_thread};

impl GraphQuery {
    /// Serializes an exact syntax query for the selected project's local identity.
    ///
    /// # Errors
    ///
    /// Refuses unbound selections, explicit local datasets and expressions inspecting identity.
    pub fn dispatched_syntax(&self, local: &SymbolAddress) -> Result<String, RiftError> {
        query_thread::run(None, || self.syntax_for(local))?
    }

    fn syntax_for(&self, local: &SymbolAddress) -> Result<String, RiftError> {
        let Some(SymbolSelection::Identified(seed)) = self
            .syntax_element_selection()
            .map(|selection| selection.symbols)
        else {
            return Err(dispatch_failure());
        };
        if self.names_local_graph() {
            return Err(dispatch_failure());
        }
        let selected = SymbolAddress::parse(seed)?;
        let replacement = NamedNode::new(local.as_str().to_owned()).map_err(|error| {
            errors::search::query_syntax_invalid()
                .detail(error.to_string())
                .error()
        })?;
        let mut query = self.query().clone();
        let Query::Select(select) = &mut query else {
            return Err(dispatch_failure());
        };
        dispatch_syntax_pattern(&mut select.expression, &selected, &replacement)?;
        Ok(query.to_string())
    }

    /// Serializes this query with its proven adjacency seed expressed in the backend's identity.
    ///
    /// # Errors
    ///
    /// Returns a query feature error when the expression has no provable adjacency seed.
    pub fn dispatched_adjacency(&self, local: &SymbolAddress) -> Result<String, RiftError> {
        query_thread::run(None, || self.adjacency_for(local))?
    }

    fn adjacency_for(&self, local: &SymbolAddress) -> Result<String, RiftError> {
        let selected = self.adjacency_selection().ok_or_else(dispatch_failure)?;
        let replacement = NamedNode::new(local.as_str().to_owned()).map_err(|error| {
            errors::search::query_syntax_invalid()
                .detail(error.to_string())
                .error()
        })?;
        let mut query = self.query().clone();
        let root = match &mut query {
            Query::Select(query) => &mut query.expression,
            Query::Ask(query) => &mut query.expression,
            Query::Construct(query) => &mut query.expression,
            Query::Describe(_) => return Err(dispatch_failure()),
        };
        let mut pending = vec![root];
        while let Some(expression) = pending.pop() {
            match expression {
                QueryExpression::Project { inner, .. }
                | QueryExpression::Distinct { inner }
                | QueryExpression::Reduced { inner }
                | QueryExpression::Slice { inner, .. } => pending.push(inner),
                QueryExpression::Group {
                    inner, aggregates, ..
                } if aggregates.iter().all(|(_, aggregate)| {
                    matches!(
                        aggregate,
                        AggregateExpression::CountSolutions { .. }
                            | AggregateExpression::FunctionCall {
                                expr: Expression::Variable(_),
                                ..
                            }
                    )
                }) =>
                {
                    pending.push(inner);
                }
                QueryExpression::OrderBy { inner, expression }
                    if expression.iter().all(variable_order) =>
                {
                    pending.push(inner);
                }
                QueryExpression::Join { left, right } => pending.extend([left.as_mut(), right]),
                QueryExpression::Bgp { patterns } => {
                    replace_patterns(patterns, &selected.seed, &replacement);
                }
                QueryExpression::Path {
                    subject, object, ..
                } => {
                    replace(subject, &selected.seed, &replacement);
                    replace(object, &selected.seed, &replacement);
                }
                _ => return Err(dispatch_failure()),
            }
        }
        Ok(query.to_string())
    }
}

fn dispatch_syntax_pattern(
    root: &mut QueryExpression,
    selected: &SymbolAddress,
    replacement: &NamedNode,
) -> Result<(), RiftError> {
    let mut pending = vec![root];
    // Admission bounds this walk; only the selected declaration's facts are translated.
    while let Some(expression) = pending.pop() {
        match expression {
            QueryExpression::Project { inner, .. }
            | QueryExpression::Distinct { inner }
            | QueryExpression::Reduced { inner }
            | QueryExpression::Slice { inner, .. } => pending.push(inner),
            QueryExpression::OrderBy { inner, expression }
                if expression.iter().all(variable_order) =>
            {
                pending.push(inner);
            }
            QueryExpression::Extend {
                inner,
                expression: Expression::NamedNode(_) | Expression::Variable(_),
                ..
            } => {
                // A projected constant retains its public identity.
                pending.push(inner);
            }
            QueryExpression::LeftJoin {
                left,
                right,
                expression: None,
            } => pending.extend([left.as_mut(), right]),
            QueryExpression::Bgp { patterns } => replace_patterns(patterns, selected, replacement),
            _ => return Err(dispatch_failure()),
        }
    }
    Ok(())
}

fn replace_patterns(patterns: &mut [TriplePattern], selected: &SymbolAddress, local: &NamedNode) {
    for triple in patterns {
        replace(&mut triple.subject, selected, local);
        replace(&mut triple.object, selected, local);
    }
}

fn variable_order(order: &OrderExpression) -> bool {
    matches!(
        order,
        OrderExpression::Asc(Expression::Variable(_))
            | OrderExpression::Desc(Expression::Variable(_))
    )
}

fn replace(term: &mut TermPattern, selected: &SymbolAddress, local: &NamedNode) {
    if let TermPattern::NamedNode(syntax_element) = term
        && syntax_element.as_str() == selected.as_str()
    {
        syntax_element.clone_from(local);
    }
}

fn dispatch_failure() -> RiftError {
    errors::search::query_feature_refused()
        .feature("a graph query without a dispatchable project seed")
        .error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sparql::GraphLimits;

    #[test]
    fn syntax_dispatch_keeps_public_projection_and_selects_local_declarations()
    -> Result<(), Box<dyn std::error::Error>> {
        let local = SymbolAddress::parse("rift://symbol/rust/app#beacon")?;
        let public = "rift://symbol/rust/app#beacon";
        let statement = format!(
            "SELECT (<{public}> AS ?symbol) ?index ?kind ?source ?parent {{ \
             ?element a :SyntaxElement; :of <{public}>; :index ?index; :kind ?kind; :source ?source \
             OPTIONAL {{ ?element :parent ?enclosing . ?enclosing :index ?parent }} \
             }} ORDER BY ?index"
        );
        let original = GraphQuery::parse(&statement, &GraphLimits::default())?;
        let dispatched = original.dispatched_syntax(&local)?;
        let parsed = GraphQuery::parse(&dispatched, &GraphLimits::default())?;
        assert_eq!(
            parsed
                .syntax_element_selection()
                .map(|selection| selection.symbols),
            Some(SymbolSelection::Identified(local.as_str()))
        );
        assert!(dispatched.contains(&format!("(<{public}> AS ?symbol)")));
        assert_eq!(
            original
                .syntax_element_selection()
                .map(|selection| selection.symbols),
            Some(SymbolSelection::Identified(public))
        );
        Ok(())
    }

    #[test]
    fn syntax_dispatch_refuses_unselected_and_identity_dependent_patterns()
    -> Result<(), Box<dyn std::error::Error>> {
        let public = "rift://symbol/rust/app#beacon";
        let local = SymbolAddress::parse("rift://symbol/rust/other#beacon")?;
        let exact = format!("?element a :SyntaxElement; :of <{public}>; :index ?index");
        for statement in [
            "SELECT ?index { ?element a :SyntaxElement; :of ?symbol; :index ?index }".to_owned(),
            format!("SELECT ?index FROM <urn:rift:graph:local> {{ {exact} }}"),
            format!("SELECT ?index {{ {exact} }} ORDER BY STR(?element)"),
            format!("SELECT ?index {{ {exact} FILTER(STR(?element) = '{public}') }}"),
            format!(
                "SELECT ?symbol {{ VALUES ?symbol {{ <{public}> <{}> }} ?element a :SyntaxElement; :of ?symbol; :index 0 }}",
                local.as_str()
            ),
            format!(
                "SELECT ?index {{ {exact} . ?element :of <{}> }}",
                local.as_str()
            ),
        ] {
            let query = GraphQuery::parse(&statement, &GraphLimits::default())?;
            assert!(query.dispatched_syntax(&local).is_err(), "{statement}");
        }
        Ok(())
    }

    #[test]
    fn dispatch_refuses_expressions_that_can_observe_backend_identity() {
        let public = "rift://symbol/rust/beacon";
        let local = SymbolAddress::parse("rift://symbol/rust/beacon").expect("local identity");
        let statement = format!(
            "SELECT ?caller {{ ?caller :references <{public}> }} ORDER BY CONTAINS(STR(?caller), 'local:docs')"
        );
        let query = GraphQuery::parse(&statement, &GraphLimits::default()).expect("valid query");
        assert!(query.adjacency_selection().is_some());
        assert!(query.dispatched_adjacency(&local).is_err());
    }

    #[test]
    fn dispatch_changes_only_the_anchor_iri() {
        let public = "rift://symbol/rust/beacon";
        let local = SymbolAddress::parse("rift://symbol/rust/beacon").expect("local identity");
        let statement = format!("SELECT ?caller {{ ?caller :references <{public}> }}");
        let original = GraphQuery::parse(&statement, &GraphLimits::default()).expect("valid query");
        let dispatched = original
            .dispatched_adjacency(&local)
            .expect("dispatched query");
        let dispatched =
            GraphQuery::parse(&dispatched, &GraphLimits::default()).expect("valid query");
        assert_eq!(
            dispatched.adjacency_selection().expect("adjacency").seed,
            local
        );
        assert_eq!(
            original
                .adjacency_selection()
                .expect("adjacency")
                .seed
                .as_str(),
            public
        );
    }
}
