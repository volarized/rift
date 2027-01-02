//! Which names an edit of a Python file reaches, for a reader that knows which it asked for.
//!
//! A file that reads another Python module gets there by names alone. It asks what the module
//! binds to a name, what a class of it declares under one, and each value it finds leads on
//! by the names written in it, which the reader asks for in turn. So one question serves every
//! lookup: what does the file state of this name, in whatever scope, or does it state nothing?
//!
//! The rows that answer it are those `python_edit` lists. A row that stands as before, but for
//! its place, answers as before. Every other row, of the source before the edit and of the one
//! after it, reaches the names it answers for:
//!
//! - a declaration and a binding, the names they are written with;
//! - a function or a class whose header differs, and a loop, a comprehension or a lambda that
//!   came, went or has other ends, every name declared, bound or appended to inside it;
//! - an `append`, the list; the call that makes a value, the names bound to that value;
//! - a `with` that became `async` or is no longer, the names its items bind;
//! - a returned value, the result of its function ([`PythonReturn::result_name`]);
//! - a deletion, a check, a base and a generated initializer, the name they are about.
//!
//! What no single name answers for is not followed: a parse error, a star import that came,
//! went or differs, a scope whose bindings nothing tells, the first or the last generated
//! initializer, and one statement that covers the whole file. There the edit is not known,
//! and every reader of the file runs again.

use std::collections::BTreeSet;

use super::edit_shift::{DeclarationEdit, EditShift};
use super::python_edit::{Moves, Names, constructs, entered, runs, text};
use super::{ByteRange, SyntaxExportBinding, SyntaxFacts, SyntaxSymbol};
use crate::{
    PythonKeyword, PythonName, PythonReturn, StaticBinding, StaticBindingKind, StaticCall,
    StaticCallee, StaticFacts,
};

/// The qualified name of the declaration that stands for the module.
const MODULE: &str = ".";

/// One of the two sources of an edit.
struct Side<'facts> {
    source: &'facts str,
    facts: &'facts StaticFacts,
    exports: &'facts [SyntaxExportBinding],
    module: Option<&'facts SyntaxSymbol>,
    /// Every other declaration.
    symbols: Vec<&'facts SyntaxSymbol>,
}

impl<'facts> Side<'facts> {
    fn new(facts: &'facts SyntaxFacts, source: &'facts str) -> Option<Self> {
        let (modules, symbols) = facts
            .symbols()
            .iter()
            .partition::<Vec<_>, _>(|symbol| symbol.qualified_name == MODULE);
        if modules.len() > 1 {
            return None;
        }
        let side = Self {
            source,
            facts: facts.static_facts()?,
            exports: facts.export_bindings().unwrap_or_default(),
            module: modules.first().copied(),
            symbols,
        };
        (!side.is_one_statement()).then_some(side)
    }

    /// Whether a function, a class or an expression covers the whole module. Its scope has
    /// the range of the module then, and only text beside it tells the two apart.
    fn is_one_statement(&self) -> bool {
        let Some(module) = self.module else {
            return true;
        };
        let covers = |range: ByteRange| range == module.item_range;
        let mut items = self.symbols.iter();
        items.any(|symbol| (runs(symbol) || constructs(symbol)) && covers(symbol.item_range))
            || self.facts.expression_scopes().iter().copied().any(covers)
    }

    fn text(&self, range: ByteRange) -> Option<&'facts str> {
        text(self.source, range)
    }

    /// Whether what follows an annotation gives its name a value.
    fn assigns(&self, annotation: ByteRange) -> bool {
        let rest = usize::try_from(annotation.end).ok();
        let rest = rest.and_then(|end| self.source.get(end..));
        rest.is_some_and(|rest| {
            rest.trim_start_matches([' ', '\t', '\\', '\r', '\n'])
                .starts_with('=')
        })
    }

    fn add_result(&self, returned: &PythonReturn, touched: &mut Names) {
        if let Some(function) = self.text(returned.function) {
            touched.0.insert(PythonReturn::result_name(function));
        }
    }

    /// The list an `append` adds to.
    fn appended(&self, call: &StaticCall) -> Option<ByteRange> {
        let StaticCallee::Member { receiver, member } = call.callee else {
            return None;
        };
        let member = self.text(member)?;
        PythonKeyword::Append.matches(member).then_some(receiver)
    }
}

/// The ranges of one side whose names an edit reaches.
#[derive(Default)]
struct Ranges {
    /// Every name a reader can have come by to a place in one of these.
    inside: Vec<ByteRange>,
    /// The calls that came, went or differ.
    calls: Vec<ByteRange>,
    /// The `with` items that came, went or differ.
    entered: BTreeSet<ByteRange>,
}

/// `ranges` in order, those that overlap as one.
fn merged(mut ranges: Vec<ByteRange>) -> Vec<ByteRange> {
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged = Vec::<ByteRange>::new();
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start < last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// Whether one of the `merged` ranges encloses `range`.
fn holds(merged: &[ByteRange], range: ByteRange) -> bool {
    let after = merged.partition_point(|held| held.start <= range.start);
    after
        .checked_sub(1)
        .is_some_and(|at| merged[at].encloses(range))
}

impl Ranges {
    fn add_symbol(&mut self, symbol: &SyntaxSymbol) {
        if runs(symbol) || constructs(symbol) {
            self.inside.extend([symbol.range, symbol.item_range]);
        }
    }

    /// Adds the names of `side` that these ranges reach.
    fn follow(self, side: &Side<'_>, touched: &mut Names) {
        let (inside, calls) = (merged(self.inside), merged(self.calls));
        for symbol in &side.symbols {
            if holds(&inside, symbol.item_range) {
                touched.add(Some(&symbol.name));
            }
        }
        for binding in side.facts.bindings() {
            // `Name = wrap(Name)` keeps the class of that name, so its arguments count.
            let is_made = match binding.kind {
                StaticBindingKind::PythonInstance { constructor } => holds(&calls, constructor),
                StaticBindingKind::PythonAlias { value } => self.entered.contains(&value),
                _ => false,
            };
            if is_made || holds(&inside, binding.name) {
                touched.add(side.text(binding.name));
            }
        }
        for returned in side.facts.python_returns() {
            if returned.value.is_some_and(|value| holds(&inside, value)) {
                side.add_result(returned, touched);
            }
        }
        for call in side.facts.calls() {
            if (holds(&inside, call.range) || holds(&calls, call.range))
                && let Some(list) = side.appended(call)
            {
                touched.add(side.text(list));
            }
        }
    }
}

/// The rows of each side that no row of the other side stands for: what is left between the
/// first rows that agree and the last ones, in the order of their places.
fn apart<'rows, T: 'rows>(
    sides: [impl IntoIterator<Item = &'rows T>; 2],
    place: impl Fn(&T) -> ByteRange,
    agrees: impl Fn(&T, &T) -> bool,
) -> [Vec<&'rows T>; 2] {
    let [mut old, mut new] = sides.map(|rows| {
        let mut rows = rows.into_iter().collect::<Vec<_>>();
        rows.sort_by_key(|row| {
            let place = place(row);
            (place.start, place.end)
        });
        rows
    });
    let behind = old.iter().rev().zip(new.iter().rev());
    let behind = behind.take_while(|(old, new)| agrees(old, new)).count();
    old.truncate(old.len() - behind);
    new.truncate(new.len() - behind);
    let before = old.iter().zip(&new);
    let before = before.take_while(|(old, new)| agrees(old, new)).count();
    [old.split_off(before), new.split_off(before)]
}

/// The part of a declaration that is read as text: of a function or a class from its first
/// decorator to its body, of any other all of it.
fn stated(symbol: &SyntaxSymbol) -> ByteRange {
    let start = symbol.range.start.min(symbol.item_range.start);
    let end = match symbol.body_range {
        Some(body) if runs(symbol) || constructs(symbol) => body.start,
        _ => symbol.range.end.max(symbol.item_range.end),
    };
    ByteRange { start, end }
}

/// Both sources and how the text between them moved.
struct Compared<'facts> {
    moves: Moves,
    before: &'facts Side<'facts>,
    after: &'facts Side<'facts>,
    touched: Names,
    /// Of the source before the edit, and of the one after it.
    ranges: [Ranges; 2],
}

impl<'facts> Compared<'facts> {
    const fn sides(&self) -> [&'facts Side<'facts>; 2] {
        [self.before, self.after]
    }

    /// Whether what no single name answers for stands as before. The end of the module moves
    /// with every edit; a result that names it takes its present place from the graph.
    fn keeps_whole(&self) -> bool {
        let modules = self.before.module.zip(self.after.module);
        if !modules.is_some_and(|(old, new)| self.moves.symbol(old, new, true)) {
            return false;
        }
        let [before, after] = self.sides().map(|side| side.facts);
        let (old, new) = (before.unsupported_bindings(), after.unsupported_bindings());
        old.len() == new.len()
            && old
                .iter()
                .zip(new)
                .all(|(old, new)| self.moves.placed(*old, *new))
            && before.python_initializers().is_empty() == after.python_initializers().is_empty()
    }

    fn symbols(&mut self) {
        let moves = self.moves;
        let rows = apart(
            self.sides().map(|side| side.symbols.iter().copied()),
            |symbol: &SyntaxSymbol| symbol.item_range,
            |old, new| moves.symbol(old, new, true) && moves.same(stated(old), stated(new)),
        );
        for (ranges, rows) in self.ranges.iter_mut().zip(rows) {
            for symbol in rows {
                self.touched.add(Some(&symbol.name));
                ranges.add_symbol(symbol);
            }
        }
    }

    /// `None` for a star import, whose names no row states.
    fn bindings(&mut self) -> Option<()> {
        let (moves, [before, after]) = (self.moves, self.sides());
        let assigns = |side: &Side<'_>, binding: &StaticBinding| match binding.kind {
            StaticBindingKind::PythonAnnotation { annotation } => side.assigns(annotation),
            _ => false,
        };
        let rows = apart(
            [before, after].map(|side| side.facts.bindings()),
            |binding| binding.name,
            |old, new| moves.binding(old, new) && assigns(before, old) == assigns(after, new),
        );
        for (side, rows) in [before, after].into_iter().zip(rows) {
            for binding in rows {
                let name = side.text(binding.name)?;
                if PythonKeyword::Star.matches(name) {
                    return None;
                }
                self.touched.add(Some(name));
            }
        }
        Some(())
    }

    fn calls(&mut self) {
        let moves = self.moves;
        let rows = apart(
            self.sides().map(|side| side.facts.calls()),
            |call| call.range,
            |old, new| moves.call(old, new),
        );
        for (ranges, rows) in self.ranges.iter_mut().zip(rows) {
            ranges.calls.extend(rows.into_iter().map(|call| call.range));
        }
    }

    fn entered(&mut self) {
        let moves = self.moves;
        let rows = apart(
            self.sides().map(|side| entered(side.facts)),
            |item| item.range,
            |old, new| moves.entered(old, new),
        );
        for (ranges, rows) in self.ranges.iter_mut().zip(rows) {
            ranges
                .entered
                .extend(rows.into_iter().map(|item| item.range));
        }
    }

    /// Deletions, checks, returned values and bases, each about one name.
    fn names(&mut self) {
        let (moves, sides) = (self.moves, self.sides());
        let deletions = apart(
            sides.map(|side| side.facts.python_deletions()),
            |deletion| deletion.name,
            |old, new| moves.deletion(old, new),
        );
        let guards = apart(
            sides.map(|side| side.facts.non_none_guards()),
            |(name, _)| *name,
            |old, new| moves.same(old.0, new.0) && moves.placed(old.1, new.1),
        );
        let class_checks = apart(
            sides.map(|side| side.facts.class_checks()),
            |check| check.name,
            |old, new| moves.class_check(old, new),
        );
        for (side, checks) in sides.into_iter().zip(class_checks) {
            for check in checks {
                self.touched.add(side.text(check.name));
            }
        }
        let returns = apart(
            sides.map(|side| side.facts.python_returns()),
            |returned| returned.value.unwrap_or(returned.function),
            |old, new| moves.returned(old, new),
        );
        for (side, returns) in sides.into_iter().zip(returns) {
            for returned in returns {
                side.add_result(returned, &mut self.touched);
            }
        }
        let bases = apart(
            sides.map(|side| side.facts.heritage_edges()),
            |edge| edge.target,
            |old, new| moves.heritage(old, new),
        );
        let rows = deletions.into_iter().zip(guards).zip(bases);
        for (side, ((deletions, guards), bases)) in sides.into_iter().zip(rows) {
            let names = deletions.into_iter().map(|deletion| deletion.name);
            let names = names.chain(guards.into_iter().map(|(name, _)| *name));
            for name in names.chain(bases.into_iter().map(|edge| edge.from)) {
                self.touched.add(side.text(name));
            }
        }
    }

    /// Loops, assignment targets and expressions that determine evaluation order.
    fn scopes(&mut self) {
        let (moves, sides) = (self.moves, self.sides());
        for rows in [
            sides.map(|side| side.facts.loops()),
            sides.map(|side| side.facts.assignments()),
            sides.map(|side| side.facts.expression_scopes()),
        ] {
            let rows = apart(rows, |range| *range, |old, new| moves.placed(*old, *new));
            for (ranges, rows) in self.ranges.iter_mut().zip(rows) {
                ranges.inside.extend(rows);
            }
        }
        let rows = apart(
            sides.map(|side| side.facts.evaluated_outside()),
            |(_, part)| *part,
            |old, new| moves.placed(old.0, new.0) && moves.placed(old.1, new.1),
        );
        for (ranges, rows) in self.ranges.iter_mut().zip(rows) {
            let scopes = rows.into_iter().map(|(scope, _)| *scope);
            ranges.inside.extend(scopes);
        }
    }

    /// Generated initializers, each about its class, and `__all__`. `None` for an initializer
    /// of a class that is not declared.
    fn stated_lists(&mut self) -> Option<()> {
        let (moves, sides) = (self.moves, self.sides());
        let initializers = apart(
            sides.map(|side| side.facts.python_initializers()),
            |initializer| initializer.class,
            |old, new| moves.initializer(old, new),
        );
        for (side, rows) in sides.into_iter().zip(initializers) {
            let classes = rows.iter().map(|initializer| initializer.class);
            let mut classes = classes.collect::<BTreeSet<_>>();
            for symbol in &side.symbols {
                if constructs(symbol) && classes.remove(&symbol.item_range) {
                    self.touched.add(Some(&symbol.name));
                }
            }
            if !classes.is_empty() {
                return None;
            }
        }
        let [old, new] = apart(
            sides.map(|side| side.exports),
            |export| export.range,
            |old, new| moves.export(old, new),
        );
        if !old.is_empty() || !new.is_empty() {
            self.touched.add(Some(PythonName::All.as_str()));
        }
        Some(())
    }

    fn touched(mut self) -> Option<BTreeSet<String>> {
        if !self.keeps_whole() {
            return None;
        }
        self.symbols();
        self.bindings()?;
        self.calls();
        self.entered();
        self.names();
        self.scopes();
        self.stated_lists()?;
        for (side, ranges) in self.sides().into_iter().zip(self.ranges) {
            ranges.follow(side, &mut self.touched);
        }
        Some(self.touched.0)
    }
}

impl SyntaxFacts {
    /// The names an edit from `old_source` to `new_source` reaches, for a Python file both
    /// parses read without an error. Each is listed as a declaration with ordinal 0, and
    /// stands for all the file states of the name in any scope, also that it states nothing.
    /// `None` when that is not known, and for equal sources.
    ///
    /// Where the inserted text can stand at several places, the reading that reaches the
    /// fewest names is taken: each of them is right.
    #[must_use]
    pub fn python_name_edit(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
    ) -> Option<DeclarationEdit> {
        if !self.is_whole_python_edit(new) {
            return None;
        }
        let before = Side::new(self, old_source)?;
        let after = Side::new(new, new_source)?;
        let edits = EditShift::alignments(old_source, new_source).into_iter();
        let edits = edits.filter_map(|shift| {
            let compared = Compared {
                moves: Moves::of(shift),
                before: &before,
                after: &after,
                touched: Names::default(),
                ranges: <[Ranges; 2]>::default(),
            };
            let names = compared.touched()?.into_iter();
            let names = names.map(|name| (name, 0)).collect();
            Some(DeclarationEdit::new(shift, names))
        });
        edits.min_by_key(DeclarationEdit::touched_count)
    }
}

#[cfg(test)]
mod tests {
    use super::super::python_edit::tests::facts;
    use super::*;

    const SOURCE: &str = "import os\n\nLIMIT = 1\nROWS = []\n\n\nclass Shape(Base):\n    \
                          size: int\n\n    def __init__(self, part: os):\n        \
                          self.part = part\n        done = 1\n\n\ndef make(count):\n    \
                          total = count\n    ROWS.append(total)\n    return total\n\n\n\
                          def after():\n    return make(1)\n";

    fn edit(before: &str, after: &str) -> Option<DeclarationEdit> {
        facts(before).python_name_edit(before, &facts(after), after)
    }

    /// Puts `edited` in place of `written` in [`SOURCE`], and takes it back.
    fn both_ways(written: &str, edited: &str) -> [Option<DeclarationEdit>; 2] {
        assert_eq!(SOURCE.matches(written).count(), 1, "{written}");
        let after = SOURCE.replacen(written, edited, 1);
        assert!(!facts(&after).has_errors(), "{after}");
        [edit(SOURCE, &after), edit(&after, SOURCE)]
    }

    /// `reached` are names the edit reaches, `beside` some that it leaves.
    fn assert_reaches(written: &str, edited: &str, reached: &[&str], beside: &[&str]) {
        for found in both_ways(written, edited) {
            let found = found.expect(edited);
            for name in reached {
                assert!(found.touches(name, 0), "{name} by {edited}");
            }
            for name in beside {
                assert!(!found.touches(name, 0), "{name} by {edited}");
            }
        }
    }

    #[test]
    fn an_edit_between_declarations_reaches_the_names_it_states() {
        let others = [
            "os", "LIMIT", "ROWS", "Shape", "size", "part", "make", "after",
        ];
        assert_reaches(
            "\n\n\ndef after():",
            "\n\n\ndef fresh():\n    return 1\n\n\ndef after():",
            &["fresh"],
            &others,
        );
        assert_reaches(
            "import os\n",
            "import os\nimport json\n",
            &["json"],
            &others,
        );
        assert_reaches(
            "LIMIT = 1\n",
            "__all__ = ['make']\nLIMIT = 1\n",
            &["__all__"],
            &others,
        );
        assert_reaches(
            "ROWS = []\n",
            "ROWS = []\n\n# Filled below.\n",
            &[],
            &others,
        );
        assert_reaches(
            "LIMIT = 1",
            "LIMIT = 2",
            &["LIMIT"],
            &["os", "ROWS", "make"],
        );
        let guarded = "if os:\n    LIMIT = 1\nelse:\n    LIMIT = None\n";
        assert_reaches("LIMIT = 1\n", guarded, &["LIMIT"], &["ROWS", "make"]);
    }

    #[test]
    fn a_changed_header_reaches_every_name_below_it() {
        let beside = ["os", "LIMIT", "Shape", "part", "after"];
        assert_reaches(
            "def make(count):",
            "def make(count, more=None):",
            &["make", "count", "more", "total", "ROWS"],
            &beside,
        );
        assert_reaches(
            "def make(count):",
            "@after\ndef make(count):",
            &["make"],
            &beside,
        );
        assert_reaches(
            "class Shape(Base):",
            "class Shape(Other):",
            &["Shape", "size", "__init__", "part"],
            &["LIMIT", "ROWS", "make", "after"],
        );
    }

    #[test]
    fn an_edit_inside_a_declaration_reaches_what_it_states_there() {
        assert_reaches(
            "    size: int\n",
            "    size: int = 1\n",
            &["size"],
            &["Shape", "part", "make"],
        );
        assert_reaches(
            "    size: int\n",
            "    size: int\n\n    def area(self):\n        return 1\n",
            &["area", "self"],
            &["Shape", "size", "part", "make"],
        );
        assert_reaches(
            "    total = count\n",
            "    global LIMIT\n    LIMIT = count\n    total = count\n",
            &["LIMIT"],
            &["Shape", "part", "make", "after"],
        );
        assert_reaches(
            "    return total\n",
            "    return count\n",
            &["make()"],
            &["Shape", "LIMIT", "make", "after"],
        );
        // Whether the list holds the value at a place above depends on the loop.
        assert_reaches(
            "    ROWS.append(total)\n",
            "    for one in count:\n        ROWS.append(total)\n",
            &["ROWS", "one"],
            &["Shape", "LIMIT", "make"],
        );
    }

    #[test]
    fn a_file_that_was_empty_states_its_first_names() {
        let found = edit("", "def make():\n    return 1\n\n\nLIMIT = 1\n").expect("an edit");
        assert!(found.touches("make", 0) && found.touches("LIMIT", 0));
    }

    #[test]
    fn an_edit_that_no_name_answers_for_is_none() {
        for (written, edited) in [
            ("import os\n", "import os\nfrom shapes import *\n"),
            ("total = count", "total = = count"),
        ] {
            let after = SOURCE.replacen(written, edited, 1);
            assert_eq!(edit(SOURCE, &after), None, "{edited}");
            assert_eq!(edit(&after, SOURCE), None, "{edited}");
        }
        assert_eq!(edit(SOURCE, SOURCE), None);
        // The names the import binds are those of the other module now.
        let star = "from shapes import *\n\n\ndef make():\n    return 1\n";
        let other = star.replacen("shapes", "tools", 1);
        assert_eq!(edit(star, &other), None);
        // The first class of the file that gets its initializer from a decorator.
        let plain = "from dataclasses import dataclass\n\n\nclass Row:\n    size: int\n";
        let made = plain.replacen("class Row", "@dataclass\nclass Row", 1);
        assert_eq!(edit(plain, &made), None);
        assert_eq!(edit(&made, plain), None);
        // The scope of the function has the range of the module.
        let alone = "def make():\n    return 1";
        assert_eq!(edit(alone, "def make():\n    return 2"), None);
    }
}
