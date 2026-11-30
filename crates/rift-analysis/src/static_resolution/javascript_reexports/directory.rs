//! Project re-export files in current path order. A file that forwards no bindings
//! opens its lookup tables when another module names it.

use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
use std::sync::Arc;

use rift_syntax::StaticFacts;

use super::super::javascript_exports::ExportFiles;
use super::super::preparation::PreparedFiles;
use super::super::{File, StaticSource, Work, replay};

pub(in crate::static_resolution) struct DeferredFile<'source> {
    pub(in crate::static_resolution) document: &'source StaticSource<'source>,
    pub(super) facts: &'source StaticFacts,
    used: usize,
    table: OnceCell<Option<Box<File<'source>>>>,
}

impl<'source> DeferredFile<'source> {
    pub(in crate::static_resolution) fn new(
        document: &'source StaticSource<'source>,
        facts: &'source StaticFacts,
        used: usize,
    ) -> Self {
        Self {
            document,
            facts,
            used,
            table: OnceCell::new(),
        }
    }

    fn materialize(&self) -> Option<&File<'source>> {
        self.table
            .get_or_init(|| {
                // The full charge has already joined the project budget in source order.
                let mut work = Work::new(self.used);
                let file = File::new(self.document, self.facts, None, &|_| false, &mut work)?;
                (!work.exhausted && work.budget.remaining() == 0).then(|| Box::new(file))
            })
            .as_deref()
    }
}

pub(super) enum Row<'a, 'source> {
    Ready(&'a File<'source>),
    Deferred(&'a DeferredFile<'source>),
}

pub(super) struct Directory<'source> {
    ready: replay::Files<'source>,
    deferred: BTreeMap<&'source str, DeferredFile<'source>>,
    failed: Cell<bool>,
}

impl<'source> Directory<'source> {
    pub(super) fn eager(ready: replay::Files<'source>) -> Self {
        Self {
            ready,
            deferred: BTreeMap::new(),
            failed: Cell::new(false),
        }
    }

    pub(super) fn captured(prepared: PreparedFiles<'source>) -> Self {
        let directory = Self {
            ready: replay::Files(Arc::new(prepared.files)),
            deferred: prepared.deferred,
            failed: Cell::new(false),
        };
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.javascript_reexport_tables",
            files = directory.ready.0.len() + directory.deferred.len(),
            deferred = directory.deferred.len(),
            reused = directory
                .ready
                .0
                .values()
                .filter(|file| file.reused_declarations)
                .count(),
            "project re-export declaration tables prepared"
        );
        directory
    }

    pub(super) fn complete(&self) -> bool {
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.javascript_reexport_directory",
            deferred = self.deferred.len(),
            materialized = self
                .deferred
                .values()
                .filter(|file| file.table.get().is_some())
                .count(),
            complete = !self.failed.get(),
            "project re-export lookups finished"
        );
        !self.failed.get()
    }

    pub(super) fn visit(&self, mut visit: impl FnMut(Row<'_, 'source>) -> Option<()>) {
        let mut pending = self.deferred.values().peekable();
        for file in self.ready.values() {
            while let Some(next) = pending.next_if(|next| next.document.path < file.document.path) {
                if visit(Row::Deferred(next)).is_none() {
                    return;
                }
            }
            if visit(Row::Ready(file)).is_none() {
                return;
            }
        }
        for next in pending {
            if visit(Row::Deferred(next)).is_none() {
                return;
            }
        }
    }
}

impl<'source> ExportFiles<'source> for Directory<'source> {
    fn get(&self, path: &str) -> Option<&File<'source>> {
        if let Some(ready) = self.ready.get(path) {
            return Some(ready);
        }
        let file = self.deferred.get(path)?.materialize();
        if file.is_none() {
            self.failed.set(true);
        }
        file
    }
}
