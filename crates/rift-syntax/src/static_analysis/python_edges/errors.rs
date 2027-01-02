//! Bindings that unread Python text can replace.

use std::ops::Range;

use rift_error::{RiftError, errors};
use tree_sitter::Node;

use super::EdgePythonKinds;
use crate::python::unread::{
    Held, Place, UnreadText, Written, dedent, element_indentation, lines, unread_text,
    written_names,
};
use crate::static_analysis::{StaticBinding, StaticBindingKind, StaticFactsParts};
use crate::{ByteRange, PythonKeyword, SyntaxLimits};

impl EdgePythonKinds {
    /// Records what the tree of a damaged file does not tell. The unread text depends on the
    /// columns of the lines around it, so no walk that stops at one statement can find it.
    pub(in crate::static_analysis) fn record_unread(
        &self,
        root: Node<'_>,
        source: &str,
        limits: SyntaxLimits,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if !root.has_error() {
            return Ok(());
        }
        let text = unread_text(root, source);
        facts.unsupported_bindings.extend(
            text.ranges
                .iter()
                .filter(|range| !range.is_empty())
                .map(byte_span),
        );
        let mut scopes = Vec::with_capacity(text.scopes.len());
        for scope in &text.scopes {
            scopes.push(Recorded {
                range: self.scope_range(scope.element)?,
                is_unsupported: false,
                names: 0,
            });
        }
        let mut unread = Unread {
            kinds: self,
            source,
            limits,
            text: &text,
            scopes,
            globals: 0,
            facts,
        };
        for place in &text.places {
            unread.place(place)?;
        }
        for string in &text.strings {
            unread.string(string)?;
        }
        Ok(())
    }
}

/// What is recorded of one scope. Places that share a scope or a line add nothing twice.
struct Recorded {
    range: ByteRange,
    is_unsupported: bool,
    /// Where the text ends whose names are recorded.
    names: usize,
}

struct Unread<'walk, 'tree> {
    kinds: &'walk EdgePythonKinds,
    source: &'walk str,
    limits: SyntaxLimits,
    text: &'walk UnreadText<'tree>,
    /// One for each scope of the text.
    scopes: Vec<Recorded>,
    /// Where the last `global` line ends.
    globals: usize,
    facts: &'walk mut StaticFactsParts,
}

impl Unread<'_, '_> {
    /// The scopes that `place` stands in lose their bindings, and the names in it are unknown.
    fn place(&mut self, place: &Place) -> Result<(), RiftError> {
        let mut outward = false;
        for line in lines(self.source, place.range.clone()) {
            match line.keyword() {
                // The statement gives the names to the module, wherever it stands.
                Some(PythonKeyword::Global) if self.globals <= line.start => {
                    let written = written_names(self.source, &(line.start..line.start), Held::Code);
                    self.globals = written.read;
                    self.record(UnreadText::MODULE, &written)?;
                }
                Some(PythonKeyword::Nonlocal) => outward = true,
                _ => {}
            }
        }
        let text = self.text;
        let mut rest = place.range.clone();
        let mut scopes = text.around(place.scope);
        while let Some((at, scope)) = scopes.next() {
            self.unsupported(at);
            if !self.runs_in(scope, rest.start) {
                continue;
            }
            let column = element_indentation(self.source, scope);
            let left = dedent(self.source, rest.clone(), column);
            self.names(at, rest.start..left.unwrap_or(rest.end))?;
            let Some(left) = left else {
                if outward {
                    for (at, _) in scopes {
                        self.unsupported(at);
                    }
                }
                return Ok(());
            };
            rest.start = left;
        }
        self.names(UnreadText::MODULE, rest)
    }

    /// A string that leaves the scopes around it can hold the declarations below an unclosed
    /// quote.
    fn string(&mut self, string: &Place) -> Result<(), RiftError> {
        let text = self.text;
        let mut rest = string.range.clone();
        let mut is_outer = false;
        for (at, scope) in text.around(string.scope) {
            if !self.kinds.definitions.contains(&scope.kind_id()) {
                continue;
            }
            if is_outer {
                self.unsupported(at);
            }
            is_outer = true;
            let column = element_indentation(self.source, scope);
            let Some(left) = dedent(self.source, rest.clone(), column) else {
                return Ok(());
            };
            rest.start = left;
        }
        if let Some(left) = dedent(self.source, rest.clone(), 0) {
            let written = written_names(self.source, &(left..rest.end), Held::String);
            self.record(UnreadText::MODULE, &written)?;
        }
        Ok(())
    }

    /// Whether text at `start` belongs to the definition `scope`, not to what is before its
    /// name.
    fn runs_in(&self, scope: Node<'_>, start: usize) -> bool {
        self.kinds.definitions.contains(&scope.kind_id())
            && scope
                .child_by_field_id(self.kinds.name.get())
                .is_some_and(|name| !name.is_missing() && name.start_byte() <= start)
    }

    /// Records the names that `range` can bind in `scope`. The rest of its last line belongs
    /// to it, so a later place on that line can be read already.
    fn names(&mut self, scope: usize, mut range: Range<usize>) -> Result<(), RiftError> {
        let read = self.scopes[scope].names;
        if range.start < read {
            if range.end <= read {
                return Ok(());
            }
            range.start = read;
        }
        let written = written_names(self.source, &range, Held::Code);
        self.scopes[scope].names = read.max(written.read);
        self.record(scope, &written)
    }

    fn record(&mut self, scope: usize, written: &Written) -> Result<(), RiftError> {
        if written.star {
            self.unsupported(UnreadText::MODULE);
        }
        let scope = self.scopes[scope].range;
        let names = written.names.iter().map(|name| StaticBinding {
            name: byte_span(name),
            scope,
            available_from: scope.start,
            kind: StaticBindingKind::Shadow,
        });
        self.facts.bindings.extend(names);
        if self.facts.bindings.len() > self.limits.syntax_elements_max() {
            return errors::syntax::facts_count_exceeded().fail();
        }
        Ok(())
    }

    fn unsupported(&mut self, scope: usize) {
        let recorded = &mut self.scopes[scope];
        if !recorded.is_unsupported && recorded.range.start < recorded.range.end {
            self.facts.unsupported_bindings.push(recorded.range);
        }
        recorded.is_unsupported = true;
    }
}

fn byte_span(range: &Range<usize>) -> ByteRange {
    ByteRange {
        start: range.start as u64,
        end: range.end as u64,
    }
}
