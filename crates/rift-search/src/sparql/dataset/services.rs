//! Search services produce immutable named graphs, usually many short rows
//! with a handful of common predicates. Keep one copy of each term and visit
//! the postings of the least frequent bound term for a triple pattern.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use oxrdf::{Dataset, Term, Triple};
use spareval::{InternalQuad, QueryableDataset};

#[derive(Debug, Default)]
pub(super) struct Facts {
    ids: HashMap<Arc<Term>, usize>,
    terms: Vec<Arc<Term>>,
    postings: Vec<Vec<usize>>,
    triples: Vec<[usize; 3]>,
}

impl Facts {
    pub(super) fn len(&self) -> usize {
        self.triples.len()
    }

    fn intern(&mut self, term: Term) -> usize {
        if let Some(&id) = self.ids.get(&term) {
            return id;
        }
        let id = self.terms.len();
        let term = Arc::new(term);
        self.ids.insert(Arc::clone(&term), id);
        self.terms.push(term);
        self.postings.push(Vec::new());
        id
    }

    pub(super) fn insert(&mut self, triple: Triple) {
        let row = [
            self.intern(triple.subject.into()),
            self.intern(triple.predicate.into()),
            self.intern(triple.object),
        ];
        // A shared symbol can be reached from several hits. RDF facts form a set.
        let shortest = row
            .iter()
            .map(|&id| &self.postings[id])
            .min_by_key(|list| list.len())
            .expect("three terms");
        if shortest.iter().any(|&i| self.triples[i] == row) {
            return;
        }
        let index = self.triples.len();
        self.triples.push(row);
        for id in row {
            let places = &mut self.postings[id];
            if places.last() != Some(&index) {
                places.push(index);
            }
        }
    }

    fn matching<'a>(
        &'a self,
        graph: &'a Term,
        pattern: [Option<&Term>; 3],
    ) -> impl Iterator<Item = InternalQuad<Term>> + use<'a> {
        let ids = pattern.map(|term| term.map(|t| self.ids.get(t).copied().unwrap_or(usize::MAX)));
        let places = ids
            .iter()
            .flatten()
            .map(|&id| self.postings.get(id).map_or(&[][..], Vec::as_slice))
            .min_by_key(|list| list.len());
        let count = places.map_or(self.len(), <[usize]>::len);
        (0..count)
            .map(move |index| self.triples[places.map_or(index, |list| list[index])])
            .filter(move |row| {
                ids.into_iter()
                    .zip(*row)
                    .all(|(bound, actual)| bound.is_none_or(|id| id == actual))
            })
            .map(move |row| InternalQuad {
                subject: (*self.terms[row[0]]).clone(),
                predicate: (*self.terms[row[1]]).clone(),
                object: (*self.terms[row[2]]).clone(),
                graph_name: Some(graph.clone()),
            })
    }
}

/// All graphs of an evaluation, including the candidate graphs it selected.
pub(in crate::sparql) struct Graphs<'a> {
    pub(super) dataset: &'a Dataset,
    pub(super) services: &'a HashMap<Term, Facts>,
}

impl<'a> QueryableDataset<'a> for Graphs<'a> {
    type InternalTerm = Term;
    type Error = Infallible;

    fn internal_quads_for_pattern(
        &self,
        subject: Option<&Term>,
        predicate: Option<&Term>,
        object: Option<&Term>,
        graph_name: Option<Option<&Term>>,
    ) -> impl Iterator<Item = Result<InternalQuad<Term>, Infallible>> + use<'a> {
        let patterns = [subject, predicate, object];
        let mut matches = Vec::new();
        match graph_name {
            Some(Some(name)) => {
                if let Some((graph, facts)) = self.services.get_key_value(name) {
                    matches.push(facts.matching(graph, patterns));
                }
            }
            Some(None) => {}
            None => {
                for (graph, facts) in self.services {
                    matches.push(facts.matching(graph, patterns));
                }
            }
        }
        self.dataset
            .internal_quads_for_pattern(subject, predicate, object, graph_name)
            .chain(matches.into_iter().flatten().map(Ok))
    }

    fn internalize_term(&self, term: Term) -> Result<Term, Infallible> {
        Ok(term)
    }

    fn externalize_term(&self, term: Term) -> Result<Term, Infallible> {
        Ok(term)
    }
}
