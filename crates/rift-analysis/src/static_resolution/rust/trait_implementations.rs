//! Implemented traits retained by the files whose type steps ran.

use rift_core::ProjectPath;
use rift_syntax::{ByteRange, RustStdName, RustSymbolKind, StaticBindingKind};

use super::receivers::UndeclaredType;
use super::value_types::is_standard_path;
use crate::static_resolution::Binding;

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
    pub(super) builds: [bool; 2],
    pub(super) foreign: bool,
    header: Box<str>,
}

/// The owner can be an associated type whose declaration settles later.
#[derive(Clone, Debug)]
pub(super) struct Kept {
    pub(super) owner: Implemented,
    pub(super) pointers: Vec<PathKey>,
    /// Iterator method, implementing crate and trait path, with applicable builds.
    pub(super) additional: Vec<(PathKey, [bool; 2])>,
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
        cells.extend(self.builds.map(|active| Cell::Count(usize::from(active))));
        cells.push(Cell::Count(usize::from(self.foreign)));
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
            let admission = file.admission_at(implementation.type_path.start);
            let conditional = admission.admitted() != Some(true);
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
            let behind = self.type_behind((file, implementation.type_path), work);
            let pointer = self
                .pointer_implementation(file, implementation.type_path, work)
                .or_else(|| {
                    let behind = behind.as_ref()?;
                    if !behind.references.is_empty() {
                        return None;
                    }
                    self.pointer_implementation(behind.written.0, behind.written.1, work)
                });
            let foreign = !conditional && behind.and_then(|behind| behind.named).is_none();
            for edge in file.heritage_from(implementation.type_path) {
                let Some(path) = self.implementation_trait(file, edge.target, work) else {
                    continue;
                };
                let foreign = foreign
                    && self
                        .declared(Namespace::Type, &path.to_path())
                        .target()
                        .is_some_and(|declared| self.available(declared));
                let builds = [
                    admission.normal != Some(false),
                    admission.test != Some(false),
                ];
                let provided = Implementation {
                    file: file.document.path.clone(),
                    ordinal,
                    declared: path,
                    conditional,
                    builds,
                    foreign,
                    header: header.into(),
                };
                let mut row = Kept {
                    owner: owner.clone(),
                    pointers: Vec::new(),
                    additional: Vec::new(),
                    implementation: provided,
                };
                self.index_trait_methods(file, &mut row, pointer.as_ref(), work);
                kept.push(row);
            }
        }
        kept
    }

    fn index_trait_methods(
        &self,
        file: &File<'source>,
        row: &mut Kept,
        pointer: Option<&(&str, String)>,
        work: &mut Work,
    ) {
        let implementation = &row.implementation;
        if (pointer.is_some() || implementation.foreign)
            && let Some(declared) = self
                .declared(Namespace::Type, &implementation.declared.to_path())
                .target()
            && let Some(source) = self.source_files.naming(declared)
        {
            super::record_declarations(declared.file.path.as_str());
            let owner_key = self.implementation_crate(file);
            let local = self.implementation_crate(source) == owner_key;
            let item = declared.symbol.item_range;
            let at = |start| ByteRange { start, end: start };
            for method in source.symbols_in_range(at(item.start)..at(item.end)) {
                work.charge();
                if method.container.as_deref() != Some(declared.symbol.qualified_name.as_str())
                    || !method
                        .kinds
                        .contains(&rift_protocol::read::SymbolKind::Callable)
                {
                    continue;
                }
                let active = source.admission_at(method.item_range.start);
                let test = if local { active.test } else { active.normal };
                let mut builds = implementation.builds;
                for (allowed, admitted) in builds.iter_mut().zip([active.normal, test]) {
                    *allowed &= admitted != Some(false);
                }
                if implementation.foreign
                    && rift_syntax::RustIteratorMethod::parse(&method.name).is_some()
                {
                    let mut key = vec![
                        method.name.clone(),
                        owner_key.unwrap_or_default().to_owned(),
                    ];
                    key.extend(implementation.declared.to_path());
                    row.additional.push((PathKey::new(&key), builds));
                }
                let Some((shape, target)) = pointer else {
                    continue;
                };
                for (build, allowed) in builds.into_iter().enumerate() {
                    if !allowed {
                        continue;
                    }
                    let mut key = pointer_prefix(shape, build, &method.name, target);
                    key.push(owner_key.unwrap_or_default().to_owned());
                    key.push(file.document.path.as_str().to_owned());
                    key.push(implementation.ordinal.to_string());
                    key.extend(implementation.declared.to_path());
                    row.pointers.push(PathKey::new(&key));
                }
            }
        }
    }

    fn pointer_implementation(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(&'static str, String)> {
        if matches!(file.binding(file.text(range)?, range.start, super::is_type_binding, work),
            Binding::Found(binding) if binding.kind == StaticBindingKind::RustTypeParameter)
        {
            return Some(("", String::new()));
        }
        let UndeclaredType::Path(path) = self.undeclared_type(file, range, work)? else {
            return None;
        };
        let shape = [
            RustStdName::BoxPath,
            RustStdName::RcPath,
            RustStdName::ArcPath,
        ]
        .into_iter()
        .find(|name| is_standard_path(&path, name.as_str()))?;
        let target = super::receivers::arguments_after(file, range, work)
            .and_then(|args| super::receivers::argument_ranges(file, args))
            .and_then(|args| self.type_behind((file, *args.first()?), work))
            .and_then(|behind| behind.named)
            .and_then(|target| self.key_path(target))
            .map(|path| path.join("::"))
            .unwrap_or_default();
        Some((shape.as_str(), target))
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

fn pointer_prefix(shape: &str, build: usize, member: &str, target: &str) -> Vec<String> {
    vec![
        shape.to_owned(),
        build.to_string(),
        member.to_owned(),
        target.to_owned(),
    ]
}

impl<'source> Namespaces<'source> {
    pub(super) fn pointer_project_method(
        &self,
        (file, position): (&File<'source>, u64),
        pointer: RustStdName,
        member: &str,
        target: Option<super::Target<'source>>,
        work: &mut Work,
    ) -> bool {
        let test_crate = self.reader_test_crate(file, position);
        let target = target
            .and_then(|target| self.key_path(target))
            .map(|path| path.join("::"));
        let shapes = [("", ""), (pointer.as_str(), "")]
            .into_iter()
            .chain(target.as_deref().map(|name| (pointer.as_str(), name)));
        for (shape, name) in shapes {
            // The dependencies and the tested crate share one lookup allowance.
            let mut remaining = super::value_types::IMPORTS_READ_MAX;
            let mut prefixes = vec![pointer_prefix(shape, 0, member, name)];
            if let Some(key) = test_crate {
                let mut local = pointer_prefix(shape, 1, member, name);
                local.push(key.to_owned());
                prefixes.push(local);
            }
            for (build, prefix) in prefixes.into_iter().enumerate() {
                crate::static_resolution::replay::lookups::record_below(
                    super::TableName::PointerTraits.into(),
                    &prefix,
                );
                let start = PathKey::new(&prefix);
                let rows = self
                    .landings
                    .pointer_traits
                    .starting_at(&start)
                    .take_while(|(path, ())| path.starts_with(&prefix));
                for (key, ()) in rows {
                    work.charge();
                    let path = key.to_path();
                    // After the pointer prefix come the implementation crate,
                    // file, ordinal, then the declared trait.
                    if build == 0 && test_crate == Some(path[4].as_str()) {
                        continue;
                    }
                    if remaining == 0 {
                        work.rust_owners.end_walk(file, "pointer traits");
                        return true;
                    }
                    remaining -= 1;
                    let Some(declared) = self.declared(Namespace::Type, &path[7..]).target() else {
                        return true;
                    };
                    if self.trait_in_scope(file, position, declared, work) != Some(false) {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(super) fn additional_project_method(
        &self,
        file: &File<'source>,
        position: u64,
        member: &str,
        work: &mut Work,
    ) -> bool {
        use crate::static_resolution::replay::lookups::{record_below, record_row};
        let prefix = [member.to_owned()];
        let table = super::TableName::AdditionalTraits;
        record_below(table.into(), &prefix);
        let test_crate = self.reader_test_crate(file, position);
        let start = PathKey::new(&prefix);
        let rows = self
            .landings
            .additional_traits
            .starting_at(&start)
            .take_while(|(path, _)| path.starts_with(&prefix));
        // The first visible or uncertain trait decides. Invisible traits
        // cannot displace a standard method, however many modules define it.
        for (step, (key, counts)) in rows.enumerate() {
            if step >= super::METHODS_MAX {
                work.rust_owners.end_walk(file, "additional traits");
                return true;
            }
            work.charge();
            let path = key.to_path();
            // The method can remain present but switch builds on a cfg edit.
            record_row(
                table.into(),
                path.as_slice(),
                Some(std::ptr::from_ref(key).addr()),
                |_| {},
            );
            let build = usize::from(test_crate == Some(path[1].as_str()));
            if counts.foreign[build] == 0 {
                continue;
            }
            let Some(declared) = self.declared(Namespace::Type, &path[2..]).target() else {
                return true;
            };
            if self.trait_in_scope(file, position, declared, work) != Some(false) {
                return true;
            }
        }
        false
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
            builds: [true; 2],
            foreign: false,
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
                    builds: [true; 2],
                    foreign: false,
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
