//! The rows of the Rust namespace tables that one publication states differently from the
//! publication before it.
//!
//! A replay reads nothing else of the tables: a pass runs again when it asked for a key
//! listed here. The list therefore names every differing key of each table it covers, the
//! derived ones included. A table that was built without its predecessor has no such list,
//! and the keys the passes asked it for are looked up again (`super::answers`).
//!
//! Rows are compared as the cells of [`Row`]. These name declarations without their
//! positions, so a declaration that only moved differs in no row, except in one that
//! states a range.

use std::collections::{BTreeMap, BTreeSet};

use super::askers::Form;
use super::lookups::{Asked, Cell, Key, Row, written_out};

/// One row before and after; `None` where the table has no row at the key.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::static_resolution) struct ChangedRow {
    pub(in crate::static_resolution) before: Option<Box<[Cell]>>,
    pub(in crate::static_resolution) after: Option<Box<[Cell]>>,
}

impl ChangedRow {
    /// Whether the key appeared or left. Only then does the answer change for a pass that
    /// asked whether the table has the key, or any key below a path.
    pub(in crate::static_resolution) const fn changes_presence(&self) -> bool {
        self.before.is_some() != self.after.is_some()
    }
}

/// The differing rows by table and key. A table that is filled in stages has a list for
/// each form a step reads.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct ChangedRows {
    tables: BTreeMap<Form, BTreeMap<Key, ChangedRow>>,
    covered: BTreeSet<Form>,
}

impl ChangedRows {
    /// States that the list names every differing row of `table`, none included.
    pub(in crate::static_resolution) fn cover(&mut self, table: impl Into<Form>) {
        self.covered.insert(table.into());
    }

    pub(super) const fn covered(&self) -> &BTreeSet<Form> {
        &self.covered
    }

    /// Whether the list names every differing row of `table`. The rows of any other table
    /// have to be compared.
    pub(in crate::static_resolution) fn covers(&self, table: impl Into<Form>) -> bool {
        self.covered.contains(&table.into())
    }

    /// States the row at `key` before and after a step of the update. A key stated in
    /// several steps keeps its first row before and its last row after, and leaves the
    /// list when these are equal.
    pub(in crate::static_resolution) fn state<Q: Asked + ?Sized>(
        &mut self,
        table: impl Into<Form>,
        key: &Q,
        before: Option<&dyn Row>,
        after: Option<&dyn Row>,
    ) {
        self.state_cells(
            table,
            key.key(),
            before.map(written_out),
            after.map(written_out),
        );
    }

    /// The same for rows that are written out already.
    pub(in crate::static_resolution) fn state_cells(
        &mut self,
        table: impl Into<Form>,
        key: Key,
        before: Option<Box<[Cell]>>,
        after: Option<Box<[Cell]>>,
    ) {
        let rows = self.tables.entry(table.into()).or_default();
        let (key, before) = match rows.remove_entry(&key) {
            Some((key, held)) => (key, held.before),
            None => (key, before),
        };
        if before != after {
            rows.insert(key, ChangedRow { before, after });
        }
    }

    /// The tables with a differing row.
    pub(super) fn forms(&self) -> impl Iterator<Item = Form> {
        let differing = self.tables.iter().filter(|(_, rows)| !rows.is_empty());
        differing.map(|(form, _)| *form)
    }

    /// Every differing row of every table.
    pub(in crate::static_resolution) fn rows(
        &self,
    ) -> impl Iterator<Item = (Form, &Key, &ChangedRow)> {
        self.tables
            .iter()
            .flat_map(|(&table, rows)| rows.iter().map(move |(key, row)| (table, key, row)))
    }

    pub(in crate::static_resolution) fn len(&self) -> usize {
        self.tables.values().map(BTreeMap::len).sum()
    }
}
