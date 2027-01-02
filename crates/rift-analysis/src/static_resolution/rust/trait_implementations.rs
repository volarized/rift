//! Implemented traits retained by the files whose type steps ran.

use rift_core::ProjectPath;
use rift_syntax::{ByteRange, RustSymbolKind};

use super::members::Implemented;
use super::stated_rows::{PathKey, Stated};
use super::{Cell, Namespace, Namespaces, Row, Work, path_cells, path_segments, structural_owner};
use crate::static_resolution::File;

/// One implementation, independent of the source objects of a publication.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Implementation {
    pub(super) file: ProjectPath,
    pub(super) ordinal: usize,
    pub(super) declared: PathKey,
    pub(super) conditional: bool,
    header: Box<str>,
}

/// The owner can be an associated type whose declaration settles later.
#[derive(Clone, Debug)]
pub(super) struct Kept {
    pub(super) owner: Implemented,
    pub(super) implementation: Implementation,
}

impl Implementation {
    /// Binding the parameters of the self type does not prove a trait
    /// obligation. Until we can prove such predicates, a constrained
    /// implementation supplies no inferred default.
    pub(super) fn has_predicates(&self) -> bool {
        self.header
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| rift_syntax::RustKeyword::Where.matches(word))
            || self.header.replace("::", "").contains(':')
    }

    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.file.as_str().len())
            .saturating_add(self.declared.bytes())
            .saturating_add(self.header.len())
    }
}

impl Row for Implementation {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::text(self.file.as_str()));
        cells.push(Cell::Count(self.ordinal));
        path_cells(&self.declared.to_path(), cells);
        cells.push(Cell::Count(usize::from(self.conditional)));
        cells.push(Cell::text(&self.header));
    }
}

impl<'source> Namespaces<'source> {
    /// All file-dependent decisions run in the incremental type step.
    pub(super) fn retained_implementations(
        &self,
        file: &File<'source>,
        work: &mut Work,
    ) -> Vec<Kept> {
        let mut kept = Vec::new();
        for (ordinal, implementation) in file.facts.inherent_impls().iter().enumerate() {
            if file.inactive(implementation.type_path) {
                continue;
            }
            let conditional = file.conditional(implementation.type_path);
            let owner = file
                .target_at(implementation.type_path)
                .filter(|target| structural_owner(*target))
                .and_then(|target| self.key_path(target))
                .map_or_else(
                    || self.implemented_type(file, implementation, work),
                    |path| Implemented::Type(PathKey::new(&path)),
                );
            let Some(target) = file.target_at(implementation.type_path) else {
                continue;
            };
            let Some(body) = target.symbol.body_range else {
                continue;
            };
            let header = ByteRange {
                start: implementation.range.start,
                end: body.start,
            };
            let Some(header) = file.text(header) else {
                continue;
            };
            for edge in file.heritage_from(implementation.type_path) {
                let Some(path) = self.implementation_trait(file, edge.target, work) else {
                    continue;
                };
                kept.push(Kept {
                    owner: owner.clone(),
                    implementation: Implementation {
                        file: file.document.path.clone(),
                        ordinal,
                        declared: path,
                        conditional,
                        header: header.into(),
                    },
                });
            }
        }
        kept
    }

    fn implementation_trait(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<PathKey> {
        let parts = path_segments(file.text(range)?, work)?;
        let path = self.resolved_path(file, range.start, &parts, work)?;
        let target = match self.declared(Namespace::Type, &path) {
            Stated::Declared(target) => target,
            Stated::Missing => self.type_target(file, range, work)?,
            Stated::Ambiguous => return None,
        };
        RustSymbolKind::Trait
            .matches(target.symbol.kind)
            .then(|| self.key_path(target))
            .flatten()
            .map(|path| PathKey::new(&path))
    }
}

#[cfg(test)]
mod tests {
    use super::{Implementation, PathKey};
    use crate::static_resolution::replay::lookups::written_out;
    use rift_core::ProjectPath;

    #[test]
    fn implementation_headers_change_the_retained_row() {
        let row = |header: &str| Implementation {
            file: ProjectPath::new("src/other.rs").expect("fixture file"),
            ordinal: 0,
            declared: PathKey::new(&["fixture".to_owned(), "Go".to_owned()]),
            conditional: false,

            header: header.into(),
        };
        let before = row("impl Go for K<u8> ");
        let after = row("impl Go for K<u16> ");
        assert_ne!(written_out(&before), written_out(&after));
    }

    #[test]
    fn only_a_changed_implementation_replaces_its_file_row() {
        use super::super::member_rows::Landings;
        let mut rows = Landings::default();
        let mut reached = std::collections::BTreeSet::new();
        let key = PathKey::new(&["fixture", "K"]);
        let row = |file: &str| {
            (
                key.clone(),
                Implementation {
                    file: ProjectPath::new(file).expect("fixture file"),
                    ordinal: 0,
                    declared: PathKey::new(&["fixture", "Go"]),
                    conditional: false,
                    header: "impl Go for K ".into(),
                },
            )
        };
        let a = [row("src/a.rs")];
        let b = [row("src/b.rs")];
        let first = &a[0].1.file;
        let other = &b[0].1.file;
        rows.replace_implementations(first, &[], &a, &mut reached);
        let held = rows.clone();
        reached.clear();
        rows.replace_implementations(first, &a, &a, &mut reached);
        assert!(reached.is_empty());
        assert!(std::ptr::eq(
            rows.implementations.get(&key).expect("retained row"),
            held.implementations.get(&key).expect("retained row")
        ));
        rows.replace_implementations(other, &[], &b, &mut reached);
        assert_eq!(reached.len(), 1);
        assert!(std::sync::Arc::ptr_eq(
            rows.implementations
                .get(&key)
                .expect("retained row")
                .get(first)
                .expect("retained row"),
            held.implementations
                .get(&key)
                .expect("retained row")
                .get(first)
                .expect("retained row")
        ));
        rows.replace_implementations(other, &b, &[], &mut reached);
        assert_eq!(rows.implementations, held.implementations);
    }
}
