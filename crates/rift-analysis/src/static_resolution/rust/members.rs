//! Prepared Rust member paths and nominal field types for a checked source set.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSize, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::{retained_arc_material, retained_map_material};

use super::{FieldType, File, Namespaces, ReadCrate, Target, Work};

/// A symbol selected while preparing this exact source set.
#[derive(Debug)]
struct FieldOwner {
    file: ProjectPath,
    ordinal: usize,
    ended: Ended,
}

/// The crate a field's type resolves in, among those that compile the owner's file.
#[derive(Debug, Clone, Copy)]
enum Ended {
    /// The crate that reads the field's type.
    Reader,
    /// The own crate of the owner's file.
    Own,
    /// The crate at this position among the crate contexts of the owner's file.
    Context(usize),
}

impl FieldOwner {
    fn capture(declared: FieldType<'_>) -> Option<Self> {
        let target = declared.owner;
        if declared
            .ended
            .is_some_and(|ended| ended.path != target.file.path.as_str())
        {
            return None;
        }
        Some(Self {
            file: target.file.path.clone(),
            ordinal: target.file.facts.symbols().element_offset(target.symbol)?,
            ended: match declared.ended {
                None => Ended::Reader,
                Some(ended) => ended.context.map_or(Ended::Own, Ended::Context),
            },
        })
    }

    fn bind<'source>(
        &self,
        files: &BTreeMap<&'source str, File<'source>>,
    ) -> Option<FieldType<'source>> {
        let file = files.get(self.file.as_str())?.document;
        let symbol = file.facts.symbols().get(self.ordinal)?;
        Some(FieldType {
            owner: Target { file, symbol },
            ended: match self.ended {
                Ended::Reader => None,
                Ended::Own => Some(None),
                Ended::Context(context) => Some(Some(context)),
            }
            .map(|context| ReadCrate {
                path: file.path.as_str(),
                context,
            }),
        })
    }
}

#[derive(Debug)]
enum Change {
    Remove,
    Move(Vec<String>),
}

/// Path edits in the original ordered declaration scan. An omitted step keeps its key.
#[derive(Debug, Default)]
pub(super) struct Relocations {
    rows: usize,
    changes: Vec<(usize, Change)>,
}

impl Relocations {
    pub(super) fn record(&mut self, original: &[String], result: Option<&[String]>) {
        let row = self.rows;
        self.rows = self.rows.saturating_add(1);
        match result {
            Some(path) if path != original => self.changes.push((row, Change::Move(path.to_vec()))),
            Some(_) => {}
            None => self.changes.push((row, Change::Remove)),
        }
    }

    fn apply(&self, row: usize, original: impl FnOnce() -> Vec<String>) -> Option<Vec<String>> {
        match self
            .changes
            .binary_search_by_key(&row, |(index, _)| *index)
            .ok()
            .and_then(|index| self.changes.get(index))
        {
            Some((_, Change::Remove)) => None,
            Some((_, Change::Move(path))) => Some(path.clone()),
            None => Some(original()),
        }
    }

    fn changes_between(&self, start: usize, end: usize) -> bool {
        let first = self.changes.partition_point(|(row, _)| *row < start);
        self.changes.get(first).is_some_and(|(row, _)| *row < end)
    }

    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        self.changes.iter().fold(
            (
                self.changes
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(usize, Change)>()),
                tracker,
            ),
            |(bytes, tracker), (_, change)| {
                let (path, tracker) = match change {
                    Change::Move(path) => path.get_heap_size_with_tracker(tracker),
                    Change::Remove => (0, tracker),
                };
                (bytes.saturating_add(path), tracker)
            },
        )
    }
}

#[derive(Debug)]
pub(in crate::static_resolution) struct PreparedMembers {
    members: Relocations,
    methods: Relocations,
    fields: BTreeMap<Vec<String>, FieldOwner>,
    used: usize,
    bytes: OnceLock<usize>,
}

impl PreparedMembers {
    pub(super) fn prepare<'source>(
        namespaces: &mut Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        previous: Option<&Arc<Self>>,
        capture: bool,
    ) -> Option<(Option<Arc<Self>>, bool)> {
        let before = work.used;
        if let Some(previous) = previous
            && previous.restore(namespaces, files)
        {
            work.used = work.used.saturating_add(previous.used);
            return Some((Some(Arc::clone(previous)), true));
        }

        let mut relocations = capture.then(|| (Relocations::default(), Relocations::default()));
        namespaces.index_members(files, work, relocations.as_mut().map(|steps| &mut steps.0))?;
        namespaces.index_methods(files, work, relocations.as_mut().map(|steps| &mut steps.1))?;
        namespaces.index_field_types(files, work)?;
        let used = work.used.saturating_sub(before);
        let saved = relocations
            .filter(|_| used > 0)
            .and_then(|(members, methods)| Self::capture(members, methods, namespaces, used))
            .map(Arc::new);
        Some((saved, false))
    }

    fn capture(
        members: Relocations,
        methods: Relocations,
        namespaces: &Namespaces<'_>,
        used: usize,
    ) -> Option<Self> {
        let fields = namespaces
            .field_types
            .prepared_rows()
            .iter()
            .map(|(path, &owner)| Some((path.clone(), FieldOwner::capture(owner)?)))
            .collect::<Option<_>>()?;
        Some(Self {
            members,
            methods,
            fields,
            used,
            bytes: OnceLock::new(),
        })
    }

    fn restore<'source>(
        &self,
        namespaces: &mut Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
    ) -> bool {
        let method_rows = namespaces
            .methods
            .prepared_rows()
            .values()
            .map(Vec::len)
            .fold(0, usize::saturating_add);
        if namespaces.members.prepared_rows().len() != self.members.rows
            || method_rows != self.methods.rows
        {
            return false;
        }
        // Check every retained endpoint before changing any namespace table.
        let Some(fields) = self
            .fields
            .iter()
            .map(|(path, owner)| Some((path.clone(), owner.bind(files)?)))
            .collect::<Option<_>>()
        else {
            return false;
        };

        if !self.members.changes.is_empty() {
            for (row, (path, target)) in namespaces.members.take_rows().into_iter().enumerate() {
                let path = self
                    .members
                    .apply(row, || path)
                    .expect("members are never removed");
                namespaces
                    .members
                    .entry(path)
                    .and_modify(|entry| *entry = None)
                    .or_insert(target);
            }
        }
        if !self.methods.changes.is_empty() {
            let mut first = 0_usize;
            for (path, methods) in namespaces.methods.take_rows() {
                let end = first.saturating_add(methods.len());
                if self.methods.changes_between(first, end) {
                    for (row, method) in (first..end).zip(methods) {
                        if let Some(path) = self.methods.apply(row, || path.clone()) {
                            super::push_method(namespaces.methods.entry(path).or_default(), method);
                        }
                    }
                } else {
                    namespaces.methods.entry(path).or_default().extend(methods);
                }
                first = end;
            }
        }
        namespaces.field_types.set_rows(fields);
        true
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (members, tracker) = self.members.retained_size(tracker);
        let (methods, tracker) = self.methods.retained_size(tracker);
        let (fields, tracker) = retained_map_material(&self.fields, tracker, |owner, tracker| {
            owner.file.get_heap_size_with_tracker(tracker)
        });
        (
            members.saturating_add(methods).saturating_add(fields),
            tracker,
        )
    }

    pub(in crate::static_resolution) fn measured_size(self: &Arc<Self>) -> usize {
        *self.bytes.get_or_init(|| {
            retained_arc_material(self, get_size2::StandardTracker::new(), Self::retained_size).0
        })
    }
}
