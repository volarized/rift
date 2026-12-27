//! The files of which only the text of a function body differs from the earlier publication.

use std::collections::BTreeMap;

use rift_core::ProjectPath;
use rift_syntax::SyntaxFacts;

/// The files with an edited function body, where a body edit is what
/// [`SyntaxFacts::body_edit`] proves to be one. Such a file declares what it declared, in
/// the same order. Only its local bindings can be others, so the place of a declaration
/// among all symbols of the file can move.
#[derive(Default)]
pub(in crate::static_resolution) struct EditedBodies(BTreeMap<ProjectPath, Places>);

/// The places of the declarations that are no local bindings, before and now, in order.
struct Places {
    before: Vec<usize>,
    now: Vec<usize>,
}

impl Places {
    fn of(facts: &SyntaxFacts) -> Vec<usize> {
        let symbols = facts.symbols().iter().enumerate();
        symbols
            .filter(|(_, symbol)| !symbol.is_rust_local_binding())
            .map(|(place, _)| place)
            .collect()
    }
}

impl EditedBodies {
    /// Adds the file at `path`, whose facts were `before` and are `now`.
    pub(in crate::static_resolution) fn insert(
        &mut self,
        path: ProjectPath,
        before: &SyntaxFacts,
        now: &SyntaxFacts,
    ) {
        let places = Places {
            before: Places::of(before),
            now: Places::of(now),
        };
        self.0.insert(path, places);
    }

    pub(in crate::static_resolution) fn contains(&self, path: &str) -> bool {
        self.0.contains_key(path)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.0.keys()
    }

    /// The place now of the declaration that was at `before` among the symbols of the file
    /// at `path`. `None` for a local binding of an edited file.
    pub(super) fn place(&self, path: &str, before: usize) -> Option<usize> {
        let Some(places) = self.0.get(path) else {
            return Some(before);
        };
        let at = places.before.binary_search(&before).ok()?;
        places.now.get(at).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_declaration_moves_past_the_locals_added_before_it() {
        let path = ProjectPath::new("src/lib.rs").expect("a path");
        let places = Places {
            before: vec![0, 2, 3],
            now: vec![0, 3, 4],
        };
        let bodies = EditedBodies(BTreeMap::from([(path, places)]));
        assert_eq!(bodies.place("src/lib.rs", 2), Some(3));
        assert_eq!(bodies.place("src/lib.rs", 1), None, "a local binding");
        assert_eq!(bodies.place("src/other.rs", 1), Some(1));
    }
}
