//! Whether an edit of one Python function body leaves what other files read of its file.
//!
//! A file that imports from a Python module looks further inside it. It reads the names the
//! module binds, the classes with their members and bases, and what a member holds:
//! `self.part = part` leads into the method, on to the parameter `part` and its annotation.
//! So a body can state something other files read, and most of a body does not.
//!
//! The rows the Python steps read of another file are, on [`SyntaxFacts`]: `symbols()`,
//! `export_bindings()` and `has_errors()`; on [`StaticFacts`]: `bindings()`, `calls()`,
//! `heritage_edges()`, `python_initializers()`, `python_deletions()`, `non_none_guards()`,
//! `class_checks()`, `python_returns()`, `python_operations()`, `loops()`,
//! `assignments()`, `expression_scopes()`, `evaluated_outside()` and `unsupported_bindings()`.
//! The rows left out here (references, keyword arguments, the lists of local reads) are read
//! by the passes over their own file alone, which run again after every edit.
//!
//! Every row outside the edited body has to stand as before. Of those inside, the rows that
//! can answer another file have to: member writes and attribute targets, `global` and
//! `nonlocal`, classes and functions, the values a function without a return annotation
//! returns, and every name one of these leads to ([`Names`]).

use std::collections::BTreeSet;

use rift_protocol::language::ShippedLanguage;
use rift_protocol::read::SymbolKind;

use super::edit_shift::EditShift;
use super::{ByteRange, PythonOverload, SyntaxExportBinding, SyntaxFacts, SyntaxSymbol};
use crate::{
    HeritageEdge, PythonBranch, PythonBuiltin, PythonClassCheck, PythonDeletion, PythonKeyword,
    PythonOperation, PythonOperationKind, PythonReturn, StaticBinding, StaticBindingKind,
    StaticCall, StaticCallee, StaticFacts, StaticPythonInitializer,
};

/// An edit inside one Python function body that no other file reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PythonBodyEdit {
    shift: EditShift,
    old_body: ByteRange,
    new_body: ByteRange,
}

impl PythonBodyEdit {
    /// The shift the positions behind the edit take.
    #[must_use]
    pub const fn shift(self) -> EditShift {
        self.shift
    }

    /// The edited body in the old and in the new source.
    #[must_use]
    pub const fn bodies(self) -> (ByteRange, ByteRange) {
        (self.old_body, self.new_body)
    }
}

/// Where the text around one changed region went.
#[derive(Clone, Copy)]
pub(super) struct Moves {
    start: u64,
    old_end: u64,
    new_end: u64,
}

impl Moves {
    pub(super) const fn of(shift: EditShift) -> Self {
        Self {
            start: shift.prefix(),
            old_end: shift.old_inside().end,
            new_end: shift.new_inside().end,
        }
    }

    const fn lands(self, old: u64, new: u64) -> bool {
        (old <= self.start && new == old)
            || (old >= self.old_end && new == old - self.old_end + self.new_end)
    }

    /// Whether both ends stand where they stood. The changed region can lie between them.
    pub(super) const fn placed(self, old: ByteRange, new: ByteRange) -> bool {
        self.lands(old.start, new.start) && self.lands(old.end, new.end)
    }

    /// Where a range whose text is read stands now; `None` when the edit reaches into it.
    const fn text(self, old: ByteRange) -> Option<ByteRange> {
        if old.end <= self.start {
            return Some(old);
        }
        if old.start < self.old_end {
            return None;
        }
        Some(ByteRange {
            start: old.start - self.old_end + self.new_end,
            end: old.end - self.old_end + self.new_end,
        })
    }

    pub(super) fn same(self, old: ByteRange, new: ByteRange) -> bool {
        self.text(old) == Some(new)
    }

    fn same_optional(self, old: Option<ByteRange>, new: Option<ByteRange>) -> bool {
        match (old, new) {
            (Some(old), Some(new)) => self.same(old, new),
            (None, None) => true,
            _ => false,
        }
    }
}

/// The `with` items of a file that give a name its value.
pub(super) fn entered(facts: &StaticFacts) -> impl Iterator<Item = &PythonOperation> {
    let operations = facts.python_operations().iter();
    operations.filter(|operation| matches!(operation.kind, PythonOperationKind::Entered { .. }))
}

/// Whether both lists have the same length and `agrees` holds for each pair.
fn pairs<T>(old: &[T], new: &[T], agrees: impl Fn(&T, &T) -> bool) -> bool {
    old.len() == new.len() && old.iter().zip(new).all(|(old, new)| agrees(old, new))
}

pub(super) fn text(source: &str, range: ByteRange) -> Option<&str> {
    source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
}

pub(super) fn runs(symbol: &SyntaxSymbol) -> bool {
    let kinds = &symbol.kinds;
    kinds.contains(&SymbolKind::Callable) || kinds.contains(&SymbolKind::Property)
}

pub(super) fn constructs(symbol: &SyntaxSymbol) -> bool {
    symbol.kinds.contains(&SymbolKind::Constructible)
}

/// `kind` with each of its ranges put through `range`. `None` when that has none for one of
/// them, or for a kind no Python source has.
fn evidence(
    kind: StaticBindingKind,
    mut range: impl FnMut(ByteRange) -> Option<ByteRange>,
) -> Option<StaticBindingKind> {
    use StaticBindingKind as Kind;
    Some(match kind {
        Kind::Local
        | Kind::Shadow
        | Kind::PythonEmptyList
        | Kind::PythonGlobal
        | Kind::PythonNonlocal
        // A branch is a place and no value, which `Moves::binding` compares.
        | Kind::PythonNone { .. } => kind,
        Kind::PythonImport { module, export } => Kind::PythonImport {
            module: range(module)?,
            export: match export {
                Some(export) => Some(range(export)?),
                None => None,
            },
        },
        Kind::PythonReceiver { class_name } => Kind::PythonReceiver {
            class_name: range(class_name)?,
        },
        Kind::PythonAnnotation { annotation } => Kind::PythonAnnotation {
            annotation: range(annotation)?,
        },
        Kind::PythonInstance { constructor } => Kind::PythonInstance {
            constructor: range(constructor)?,
        },
        Kind::PythonAlias { value } => Kind::PythonAlias {
            value: range(value)?,
        },
        Kind::PythonElement { iterable, position } => Kind::PythonElement {
            iterable: range(iterable)?,
            position,
        },
        Kind::PythonUnpacked { value, position } => Kind::PythonUnpacked {
            value: range(value)?,
            position,
        },
        Kind::PythonMemberWrite { receiver } => Kind::PythonMemberWrite {
            receiver: range(receiver)?,
        },
        Kind::PythonFunction {
            annotation,
            decorator,
            result,
        } => Kind::PythonFunction {
            result,
            annotation: range(annotation)?,
            decorator: match decorator {
                Some(decorator) => Some(range(decorator)?),
                None => None,
            },
        },
        Kind::PythonModule { module } => Kind::PythonModule {
            module: range(module)?,
        },
        _ => return None,
    })
}

/// How often the values of a body are followed. Each round leads on through every name bound
/// before its use, so only names bound the other way round take a further one.
const ROUNDS_MAX: usize = 16;

/// The names whose rows in the edited body can answer another file: those the module binds
/// or a function declares `global` or `nonlocal`, those a member write, an attribute target
/// or a class in the body names, those a returned value names, and those their values name in
/// turn. A builtin the resolution asks for is one as well, because any binding of it in the
/// file hides it.
#[derive(Default)]
pub(super) struct Names(pub(super) BTreeSet<String>);

impl Names {
    fn hold(&self, name: &str) -> bool {
        self.0.contains(name) || PythonBuiltin::parse(name).is_some()
    }

    /// Adds every identifier in `text`. A quoted annotation is text too. An identifier can
    /// hold marks that are no letters, and only a space or an ASCII character ends one. The
    /// resolution drops any space around a quoted name.
    pub(super) fn add(&mut self, text: Option<&str>) {
        let words = text.unwrap_or_default().split(|character: char| {
            character.is_whitespace()
                || (character.is_ascii() && character != '_' && !character.is_ascii_alphanumeric())
        });
        for word in words.filter(|word| !word.is_empty()) {
            if !self.0.contains(word) {
                self.0.insert(word.to_owned());
            }
        }
    }

    /// The names for both sides of an edit. `None` for a binding no Python source has, and
    /// when the values lead on for more than [`ROUNDS_MAX`] rounds.
    fn of(sides: [&Side<'_>; 2]) -> Option<Self> {
        let mut names = Self::default();
        for side in sides {
            side.start(&mut names);
        }
        for _ in 0..ROUNDS_MAX {
            let before = names.0.len();
            for side in sides {
                side.follow(&mut names)?;
            }
            if names.0.len() == before {
                return Some(names);
            }
        }
        None
    }
}

/// One of the two sources with the body that differs.
struct Side<'facts> {
    source: &'facts str,
    symbols: &'facts [SyntaxSymbol],
    facts: &'facts StaticFacts,
    exports: &'facts [SyntaxExportBinding],
    body: ByteRange,
    /// The functions whose local names no other file finds by a qualified name: the edited
    /// one and those inside it, each unless a class has the same qualified name.
    functions: BTreeSet<&'facts str>,
    /// The names a class in the body has.
    classes: BTreeSet<&'facts str>,
    /// Where the functions in the body that a function declares are named. Another file gets
    /// the result of one only through a value that names it.
    locals: BTreeSet<u64>,
    /// Where the function of the body is named, when another file gets no class from its
    /// result: it is such a one and no value names it, or it returns a name without a class.
    unread: Option<u64>,
    /// The names bound to an empty list outside the body, whose elements are what the file
    /// appends anywhere in their scope.
    lists: BTreeSet<&'facts str>,
    /// The calls of `append`, each with the text of its receiver.
    appends: Vec<(&'facts str, &'facts StaticCall)>,
}

/// The rows of one side that have to stand as before.
struct Rows<'facts> {
    symbols: Vec<&'facts SyntaxSymbol>,
    bindings: Vec<&'facts StaticBinding>,
    /// The `with` items that give these a value.
    entered: Vec<&'facts PythonOperation>,
    calls: Vec<&'facts StaticCall>,
    deletions: Vec<&'facts PythonDeletion>,
    guards: Vec<(ByteRange, ByteRange)>,
    class_checks: Vec<PythonClassCheck>,
    returns: Vec<&'facts PythonReturn>,
    loops: Vec<ByteRange>,
    targets: Vec<ByteRange>,
    expressions: Vec<ByteRange>,
    evaluated_outside: Vec<(ByteRange, ByteRange)>,
}

impl<'facts> Side<'facts> {
    fn new(
        facts: &'facts SyntaxFacts,
        source: &'facts str,
        function: &SyntaxSymbol,
    ) -> Option<Self> {
        let body = function.body_range?;
        let rows = facts.static_facts()?;
        let symbols = facts.symbols();
        let is_inside = |symbol: &SyntaxSymbol| body.encloses(symbol.item_range);
        let classes = symbols
            .iter()
            .filter(|symbol| constructs(symbol))
            .collect::<Vec<_>>();
        let class_paths = classes
            .iter()
            .map(|class| class.qualified_name.as_str())
            .collect::<BTreeSet<_>>();
        let functions = symbols
            .iter()
            .filter(|symbol| runs(symbol))
            .filter(|symbol| symbol.item_range == function.item_range || is_inside(symbol))
            .map(|symbol| symbol.qualified_name.as_str())
            .filter(|path| !class_paths.contains(path))
            .collect::<BTreeSet<_>>();
        let locals = symbols
            .iter()
            .filter(|symbol| runs(symbol) && is_inside(symbol))
            .filter(|symbol| {
                let container = symbol.container.as_deref();
                container.is_some_and(|container| functions.contains(container))
            })
            .filter_map(|symbol| Some(symbol.name_range?.start))
            .collect();
        let lists = rows
            .bindings()
            .iter()
            .filter(|binding| binding.kind == StaticBindingKind::PythonEmptyList)
            .filter(|binding| !body.encloses(binding.name))
            .filter_map(|binding| text(source, binding.name))
            .collect();
        let appends = rows
            .calls()
            .iter()
            .filter_map(|call| {
                let StaticCallee::Member { receiver, member } = call.callee else {
                    return None;
                };
                let is_append = text(source, member)
                    .is_some_and(|member| PythonKeyword::Append.matches(member));
                Some((text(source, receiver).filter(|_| is_append)?, call))
            })
            .collect();
        let is_local = function.container.as_deref().is_some_and(|container| {
            let mut around = symbols.iter().filter(|symbol| runs(symbol));
            !class_paths.contains(container)
                && around.any(|symbol| symbol.qualified_name == container)
        });
        let mut side = Self {
            source,
            symbols,
            facts: rows,
            exports: facts.export_bindings().unwrap_or_default(),
            body,
            functions,
            classes: classes
                .iter()
                .filter(|class| is_inside(class))
                .map(|class| class.name.as_str())
                .collect(),
            locals,
            unread: None,
            lists,
            appends,
        };
        if (is_local && !side.reads(function)) || side.returns_no_class(function) {
            side.unread = function.name_range.map(|name| name.start);
        }
        Some(side)
    }

    fn text(&self, range: ByteRange) -> Option<&'facts str> {
        text(self.source, range)
    }

    /// Adds the names the rows of the file itself select.
    fn start(&self, names: &mut Names) {
        for binding in self.facts.bindings() {
            let is_module = binding.scope.start == 0
                && usize::try_from(binding.scope.end) == Ok(self.source.len());
            let is_redirected = matches!(
                binding.kind,
                StaticBindingKind::PythonGlobal | StaticBindingKind::PythonNonlocal
            );
            let is_inside = self.body.encloses(binding.name);
            let name = self.text(binding.name);
            if is_redirected || (is_module && !is_inside) {
                names.add(name);
            } else if is_inside
                && let Some((receiver, _)) = name.and_then(|name| name.rsplit_once('.'))
            {
                names.add(Some(receiver));
            }
        }
        for class in self.symbols.iter().filter(|symbol| constructs(symbol)) {
            if self.body.encloses(class.item_range) {
                // From the first decorator on: `@dataclass` states the initializer.
                names.add(self.text(class.range));
            }
        }
    }

    /// Whether another file can ask for the result `returned` is part of.
    fn gives(&self, returned: &PythonReturn, names: &Names) -> bool {
        let function = returned.function;
        self.unread != Some(function.start)
            && (!self.locals.contains(&function.start)
                || self.text(function).is_none_or(|name| names.hold(name)))
    }

    /// Whether a value in the file names `function`, which another function declares, or a
    /// statement gives that name to a scope around it.
    fn reads(&self, function: &SyntaxSymbol) -> bool {
        let mut names = Names::default();
        for binding in self.facts.bindings() {
            if matches!(
                binding.kind,
                StaticBindingKind::PythonGlobal | StaticBindingKind::PythonNonlocal
            ) {
                names.add(self.text(binding.name));
            }
            let read = evidence(binding.kind, |range| {
                names.add(self.text(range));
                Some(range)
            });
            if read.is_none() {
                return true;
            }
        }
        let values = self.facts.python_returns().iter();
        let values = values.filter_map(|returned| returned.value);
        for value in values.chain(self.appends.iter().map(|(_, call)| call.range)) {
            names.add(self.text(value));
        }
        names.0.contains(&function.name)
    }

    /// Whether `function` returns a name of its own that holds no object of a known class,
    /// however often it is bound. The result has no class then, whatever else is returned.
    fn returns_no_class(&self, function: &SyntaxSymbol) -> bool {
        let named = function.name_range.map(|name| name.start);
        let returns = self.facts.python_returns().iter();
        let returned = returns
            .filter(|returned| Some(returned.function.start) == named)
            .filter_map(|returned| returned.value.and_then(|value| self.text(value)))
            .collect::<BTreeSet<_>>();
        if returned.is_empty() {
            return false;
        }
        let numbers = self
            .facts
            .python_operations()
            .iter()
            .filter(|operation| matches!(operation.kind, crate::PythonOperationKind::Number { .. }))
            .map(|operation| operation.range)
            .collect::<BTreeSet<_>>();
        let mut plain = BTreeSet::new();
        let mut held = BTreeSet::new();
        for binding in self.facts.bindings() {
            let is_own = binding.scope == function.item_range;
            if !is_own && !self.body.encloses(binding.name) {
                continue;
            }
            let Some(name) = self.text(binding.name) else {
                continue;
            };
            let is_plain = binding.kind == StaticBindingKind::Shadow
                || matches!(binding.kind, StaticBindingKind::PythonAlias { value }
                    if numbers.contains(&value));
            if !is_plain {
                held.insert(name);
            } else if is_own && returned.contains(name) {
                plain.insert(name);
            }
        }
        let checks = self.facts.class_checks().iter();
        let checks = checks.filter(|check| self.body.encloses(check.name));
        held.extend(checks.filter_map(|check| self.text(check.name)));
        plain.difference(&held).next().is_some()
    }

    /// Adds the names that the values of the names so far lead to. A value mostly names what
    /// stands before it, so the last binding comes first.
    fn follow(&self, names: &mut Names) -> Option<()> {
        for returned in self.facts.python_returns() {
            if returned
                .value
                .is_some_and(|value| self.body.encloses(value))
                && self.gives(returned, names)
            {
                names.add(returned.value.and_then(|value| self.text(value)));
            }
        }
        for binding in self.facts.bindings().iter().rev() {
            if self.body.encloses(binding.name) && self.answers(binding, names) {
                evidence(binding.kind, |range| {
                    names.add(self.text(range));
                    Some(range)
                })?;
            }
        }
        for check in self.facts.class_checks() {
            if self.body.encloses(check.name) && self.keeps(check.name, names) {
                names.add(self.text(check.annotation));
            }
        }
        for (list, call) in &self.appends {
            if self.fills(list, names) {
                names.add(self.text(call.range));
            }
        }
        Some(())
    }

    /// Whether another file can read `binding`, a row of the body.
    fn answers(&self, binding: &StaticBinding, names: &Names) -> bool {
        let is_write = matches!(
            binding.kind,
            StaticBindingKind::PythonMemberWrite { .. }
                | StaticBindingKind::PythonGlobal
                | StaticBindingKind::PythonNonlocal
        );
        is_write
            || self.text(binding.name).is_none_or(|name| {
                name.contains('.') || PythonKeyword::Star.matches(name) || names.hold(name)
            })
    }

    /// Whether another file can read the name written at `name`.
    fn keeps(&self, name: ByteRange, names: &Names) -> bool {
        !self.body.encloses(name) || self.text(name).is_none_or(|name| names.hold(name))
    }

    /// Whether an `append` to a list of this name adds an element another file can ask for.
    fn fills(&self, list: &str, names: &Names) -> bool {
        self.lists.contains(list) || names.hold(list)
    }

    /// Whether another file can read `symbol`.
    fn declares(&self, symbol: &SyntaxSymbol, names: &Names) -> bool {
        let container = symbol.container.as_deref();
        !self.body.encloses(symbol.item_range)
            || runs(symbol)
            || constructs(symbol)
            || container.is_none_or(|container| !self.functions.contains(container))
            || names.hold(&symbol.name)
    }

    /// The calls that make the value of `binding` where it keeps the class of that name, as
    /// `Name = wrap(Name)` does: their arguments count.
    fn wrapping(&self, binding: &StaticBinding) -> Vec<ByteRange> {
        let StaticBindingKind::PythonInstance { constructor } = binding.kind else {
            return Vec::new();
        };
        let name = self.text(binding.name);
        if !name.is_some_and(|name| self.classes.contains(name)) {
            return Vec::new();
        }
        let calls = self.facts.calls().iter();
        let made = calls.filter(|call| call.callee_range == constructor);
        made.map(|call| call.range).collect()
    }

    /// The `with` items that give one of `bindings` its value.
    fn entered(&self, bindings: &[&StaticBinding]) -> Vec<&'facts PythonOperation> {
        let values = bindings.iter().filter_map(|binding| match binding.kind {
            StaticBindingKind::PythonAlias { value } => Some(value),
            _ => None,
        });
        let values = values.collect::<BTreeSet<_>>();
        let entered = entered(self.facts);
        entered
            .filter(|item| values.contains(&item.range))
            .collect()
    }

    fn rows(&self, names: &Names) -> Option<Rows<'facts>> {
        let mut bindings = Vec::new();
        let mut values = Vec::new();
        // Where a lookup of another file can come to in the body.
        let mut points = BTreeSet::new();
        for binding in self.facts.bindings() {
            let is_inside = self.body.encloses(binding.name);
            if is_inside && !self.answers(binding, names) {
                continue;
            }
            bindings.push(binding);
            if !is_inside {
                continue;
            }
            points.insert(binding.name.start);
            evidence(binding.kind, |range| {
                points.insert(range.start);
                values.push(range);
                Some(range)
            })?;
            values.extend(self.wrapping(binding));
        }
        let mut symbols = Vec::new();
        for symbol in self.symbols {
            if !self.declares(symbol, names) {
                continue;
            }
            symbols.push(symbol);
            if self.body.encloses(symbol.item_range) {
                points.insert(symbol.item_range.start);
            }
        }
        for (list, call) in &self.appends {
            if self.fills(list, names) {
                points.insert(call.range.start);
                values.push(call.range);
            }
        }
        let returns = self.facts.python_returns().iter();
        let returns = returns.filter(|returned| self.gives(returned, names));
        let returns = returns.collect::<Vec<_>>();
        for returned in &returns {
            if let Some(value) = returned.value.filter(|value| self.body.encloses(*value)) {
                points.insert(value.start);
                values.push(value);
            }
        }
        let class_checks = self.facts.class_checks().iter().copied();
        let class_checks = class_checks.filter(|check| self.keeps(check.name, names));
        let class_checks = class_checks.collect::<Vec<_>>();
        for check in &class_checks {
            if self.body.encloses(check.name) {
                points.extend([check.name.start, check.annotation.start]);
            }
        }
        let calls = self.facts.calls().iter();
        // The furthest end of the values that start up to each one.
        values.sort_unstable_by_key(|value| value.start);
        let mut end = 0;
        for value in &mut values {
            end = end.max(value.end);
            value.end = end;
        }
        let calls = calls.filter(|call| {
            let before = values.partition_point(|value| value.start <= call.range.start);
            let last = before.checked_sub(1).and_then(|last| values.get(last));
            last.is_some_and(|value| call.range.end <= value.end)
        });
        let around = |range: ByteRange| {
            !self.body.encloses(range) || points.range(range.start..range.end).next().is_some()
        };
        let ranges = |ranges: &[ByteRange]| {
            let ranges = ranges.iter().copied();
            ranges.filter(|range| around(*range)).collect::<Vec<_>>()
        };
        let deletions = self.facts.python_deletions().iter();
        let guards = self.facts.non_none_guards().iter().copied();
        let evaluated_outside = self.facts.evaluated_outside().iter().copied();
        Some(Rows {
            symbols,
            entered: self.entered(&bindings),
            bindings,
            calls: calls.collect(),
            deletions: deletions
                .filter(|deletion| self.keeps(deletion.name, names))
                .collect(),
            guards: guards
                .filter(|(name, _)| self.keeps(*name, names))
                .collect(),
            class_checks,
            returns,
            loops: ranges(self.facts.loops()),
            targets: ranges(self.facts.assignments()),
            expressions: ranges(self.facts.expression_scopes()),
            evaluated_outside: evaluated_outside
                .filter(|(scope, _)| around(*scope))
                .collect(),
        })
    }
}

impl Moves {
    pub(super) fn binding(self, old: &StaticBinding, new: &StaticBinding) -> bool {
        self.same(old.name, new.name)
            && self.placed(old.scope, new.scope)
            && self.lands(old.available_from, new.available_from)
            && match (old.kind, new.kind) {
                (
                    StaticBindingKind::PythonNone { branch: old },
                    StaticBindingKind::PythonNone { branch: new },
                ) => self.branch(old, new),
                (old, new) => evidence(old, |range| self.text(range)) == Some(new),
            }
    }

    fn branch(self, old: Option<PythonBranch>, new: Option<PythonBranch>) -> bool {
        match (old, new) {
            (Some(old), Some(new)) => {
                self.placed(old.statement, new.statement) && self.placed(old.clause, new.clause)
            }
            (None, None) => true,
            _ => false,
        }
    }

    /// Whether two `with` items give their name the same. The `async` stands before the item.
    pub(super) fn entered(self, old: &PythonOperation, new: &PythonOperation) -> bool {
        let is_async = |item: &PythonOperation| {
            matches!(
                item.kind,
                PythonOperationKind::Entered { is_async: true, .. }
            )
        };
        self.same(old.range, new.range) && is_async(old) == is_async(new)
    }

    pub(super) fn call(self, old: &StaticCall, new: &StaticCall) -> bool {
        self.same(old.range, new.range)
            && self.same(old.callee_range, new.callee_range)
            && match (old.callee, new.callee) {
                (
                    StaticCallee::Member { receiver, member },
                    StaticCallee::Member {
                        receiver: new_receiver,
                        member: new_member,
                    },
                ) => self.same(receiver, new_receiver) && self.same(member, new_member),
                (old, new) => old == new,
            }
    }

    pub(super) fn deletion(self, old: &PythonDeletion, new: &PythonDeletion) -> bool {
        self.same(old.name, new.name)
            && self.placed(old.function, new.function)
            && self.placed(old.block, new.block)
    }

    pub(super) fn class_check(self, old: &PythonClassCheck, new: &PythonClassCheck) -> bool {
        self.same(old.name, new.name)
            && self.same(old.annotation, new.annotation)
            && self.placed(old.condition, new.condition)
            && self.placed(old.holds, new.holds)
    }

    pub(super) fn returned(self, old: &PythonReturn, new: &PythonReturn) -> bool {
        self.same(old.function, new.function) && self.same_optional(old.value, new.value)
    }

    pub(super) fn heritage(self, old: &HeritageEdge, new: &HeritageEdge) -> bool {
        self.same(old.from, new.from) && self.same(old.target, new.target) && old.kind == new.kind
    }

    pub(super) fn initializer(
        self,
        old: &StaticPythonInitializer,
        new: &StaticPythonInitializer,
    ) -> bool {
        self.placed(old.class, new.class)
            && self.same(old.decorator, new.decorator)
            && self.same_optional(old.base, new.base)
            && pairs(&old.fields, &new.fields, |old, new| {
                self.same(old.name, new.name) && self.same(old.annotation, new.annotation)
            })
    }

    pub(super) fn export(self, old: &SyntaxExportBinding, new: &SyntaxExportBinding) -> bool {
        old.kind == new.kind
            && old.type_only == new.type_only
            && old.container == new.container
            && self.placed(old.range, new.range)
            && self.same_optional(old.local, new.local)
            && self.same_optional(old.exported, new.exported)
            && self.same_optional(old.source, new.source)
    }

    fn overload(self, old: Option<&PythonOverload>, new: Option<&PythonOverload>) -> bool {
        match (old, new) {
            (
                Some(PythonOverload::Overload {
                    import_statement,
                    module,
                    imported,
                    binding,
                    decorator,
                }),
                Some(PythonOverload::Overload {
                    import_statement: new_statement,
                    module: new_module,
                    imported: new_imported,
                    binding: new_binding,
                    decorator: new_decorator,
                }),
            ) => {
                self.same(*import_statement, *new_statement)
                    && self.same(*module, *new_module)
                    && self.same_optional(*imported, *new_imported)
                    && self.same(*binding, *new_binding)
                    && self.same(*decorator, *new_decorator)
            }
            (old, new) => old == new,
        }
    }

    /// Whether `new` declares what `old` did. The documentation of the edited function lies
    /// in its body, and no step reads it, nor where any documentation stands.
    pub(super) fn symbol(self, old: &SyntaxSymbol, new: &SyntaxSymbol, is_edited: bool) -> bool {
        let SyntaxSymbol {
            name,
            qualified_name,
            declaration_ordinal,
            container,
            range,
            item_range,
            name_range,
            body_range,
            attributes,
        } = old;
        let crate::SyntaxAttributes {
            kind,
            syntax_element_kind,
            kinds,
            visibility,
            signatures,
            documentation,
            documentation_ranges: _,
            module_path,
            python_overload,
            rust_structural_impl: _,
            ecmascript_implicit_export: _,
        } = attributes.as_ref();
        let placed = |old: Option<ByteRange>, new: Option<ByteRange>| match (old, new) {
            (Some(old), Some(new)) => self.placed(old, new),
            (None, None) => true,
            _ => false,
        };
        *name == new.name
            && *qualified_name == new.qualified_name
            && *declaration_ordinal == new.declaration_ordinal
            && *container == new.container
            && *kind == new.kind
            && *syntax_element_kind == new.syntax_element_kind
            && *kinds == new.kinds
            && *visibility == new.visibility
            && self.placed(*range, new.range)
            && self.placed(*item_range, new.item_range)
            && placed(*name_range, new.name_range)
            && placed(*body_range, new.body_range)
            && *signatures == new.signatures
            && (is_edited || *documentation == new.documentation)
            && *module_path == new.module_path
            && self.overload(python_overload.as_deref(), new.python_overload.as_deref())
    }

    /// Whether every row another file can read stands as before.
    fn keep(self, before: &Side<'_>, after: &Side<'_>, edited: ByteRange) -> Option<bool> {
        let names = Names::of([before, after])?;
        let (old, new) = (before.rows(&names)?, after.rows(&names)?);
        let ranges = |old: &[ByteRange], new: &[ByteRange]| {
            pairs(old, new, |old, new| self.placed(*old, *new))
        };
        // Decorators, bases and what follows an annotation are read as text, so a function or
        // a class inside the body must not hold the edit.
        let is_apart = |old: &SyntaxSymbol, new: &SyntaxSymbol| {
            let is_item = runs(old) || constructs(old);
            !is_item || !before.body.encloses(old.item_range) || self.same(old.range, new.range)
        };
        let agrees = pairs(&old.symbols, &new.symbols, |old, new| {
            self.symbol(old, new, old.item_range == edited) && is_apart(old, new)
        }) && pairs(&old.bindings, &new.bindings, |old, new| {
            self.binding(old, new)
        }) && pairs(&old.entered, &new.entered, |old, new| {
            self.entered(old, new)
        }) && pairs(&old.calls, &new.calls, |old, new| self.call(old, new))
            && pairs(&old.deletions, &new.deletions, |old, new| {
                self.deletion(old, new)
            })
            && pairs(&old.guards, &new.guards, |old, new| {
                self.same(old.0, new.0) && self.placed(old.1, new.1)
            })
            && pairs(&old.class_checks, &new.class_checks, |old, new| {
                self.class_check(old, new)
            })
            && pairs(&old.returns, &new.returns, |old, new| {
                self.returned(old, new)
            })
            && ranges(&old.loops, &new.loops)
            && ranges(&old.targets, &new.targets)
            && ranges(&old.expressions, &new.expressions)
            && pairs(
                &old.evaluated_outside,
                &new.evaluated_outside,
                |old, new| self.placed(old.0, new.0) && self.placed(old.1, new.1),
            );
        let (before_rows, after_rows) = (before.facts, after.facts);
        Some(
            agrees
                && ranges(
                    before_rows.unsupported_bindings(),
                    after_rows.unsupported_bindings(),
                )
                && pairs(
                    before_rows.heritage_edges(),
                    after_rows.heritage_edges(),
                    |old, new| self.heritage(old, new),
                )
                && pairs(
                    before_rows.python_initializers(),
                    after_rows.python_initializers(),
                    |old, new| self.initializer(old, new),
                )
                && pairs(before.exports, after.exports, |old, new| {
                    self.export(old, new)
                }),
        )
    }
}

impl SyntaxFacts {
    /// The edit from `old_source` to `new_source` when it lies in one Python function body
    /// and every row another file reads of this one stands in `new` as before, but for its
    /// place. `None` is a miss: the caller treats the file as changed. Both parses have to be
    /// free of errors and to hold every declaration.
    #[must_use]
    pub fn python_body_edit(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
    ) -> Option<PythonBodyEdit> {
        if !self.is_whole_python_edit(new) {
            return None;
        }
        EditShift::alignments(old_source, new_source)
            .into_iter()
            .find_map(|shift| self.body_edit_at(old_source, new, new_source, shift))
    }

    /// Whether these facts and `new` are of Python sources read under the same limits, free
    /// of errors and with every declaration.
    pub(super) fn is_whole_python_edit(&self, new: &Self) -> bool {
        ShippedLanguage::of(&self.language) == Some(ShippedLanguage::Python)
            && new.language == self.language
            && !self.has_errors
            && !new.has_errors
            && self.syntax_limits.is_some()
            && new.syntax_limits == self.syntax_limits
            && self.left_out_declarations == 0
            && new.left_out_declarations == 0
    }

    fn body_edit_at(
        &self,
        old_source: &str,
        new: &Self,
        new_source: &str,
        shift: EditShift,
    ) -> Option<PythonBodyEdit> {
        let moves = Moves::of(shift);
        let mut around = self
            .symbols
            .iter()
            .filter(|symbol| runs(symbol))
            .filter_map(|symbol| Some((symbol.body_range?, symbol)))
            .filter(|(body, _)| body.start <= moves.start && moves.old_end <= body.end)
            .collect::<Vec<_>>();
        // Text at the end of an inner body can belong to the outer one.
        around.sort_by_key(|(body, _)| body.end - body.start);
        around.into_iter().find_map(|(old_body, function)| {
            let now = new.symbols.iter().find(|symbol| {
                runs(symbol)
                    && symbol.qualified_name == function.qualified_name
                    && symbol.declaration_ordinal == function.declaration_ordinal
            })?;
            let new_body = now.body_range?;
            if !moves.placed(old_body, new_body) {
                return None;
            }
            let before = Side::new(self, old_source, function)?;
            let after = Side::new(new, new_source, now)?;
            let is_kept = moves.keep(&before, &after, function.item_range)?;
            is_kept.then_some(PythonBodyEdit {
                shift,
                old_body,
                new_body,
            })
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use rift_core::ProjectPath;

    use super::*;
    use crate::provider::{SyntaxLimits, SyntaxSource};

    const SOURCE: &str = "import os\n\nLIMIT = 1\nROWS = []\n\n\nclass Shape:\n    \
                          def __init__(self, part: os):\n        self.part = part\n        \
                          done = 1\n\n\ndef make(count):\n    total = count\n    \
                          return total\n\n\ndef after():\n    return make(1)\n";

    pub(in crate::document) fn facts(source: &str) -> Arc<SyntaxFacts> {
        let key = rift_core::FileKey::released(
            concat!(module_path!(), "::facts").to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );
        let path = ProjectPath::new("shapes.py").expect("valid path");
        crate::registry::provider_for_extension("py")
            .expect("the Python provider claims py")
            .analyze(
                SyntaxSource {
                    path: &path,
                    text: source,
                    identity: Some(&key),
                },
                SyntaxLimits::default(),
            )
            .expect("the Python fixture parses")
            .shared_facts()
    }

    fn edit(before: &str, after: &str) -> Option<PythonBodyEdit> {
        facts(before).python_body_edit(before, &facts(after), after)
    }

    /// Puts `edited` in place of `written` in [`SOURCE`], and takes it back.
    fn both_ways(written: &str, edited: &str) -> [bool; 2] {
        assert_eq!(SOURCE.matches(written).count(), 1, "{written}");
        let after = SOURCE.replacen(written, edited, 1);
        assert!(!facts(&after).has_errors(), "{after}");
        [edit(SOURCE, &after), edit(&after, SOURCE)].map(|edit| edit.is_some())
    }

    #[test]
    fn an_edit_of_what_only_the_body_reads_is_a_body_edit() {
        for (written, edited) in [
            ("    total = count\n", "    total = count\n    more = 2\n"),
            ("    total = count\n", "    after()\n    total = count\n"),
            ("    return make(1)\n", "    more = 2\n    return make(1)\n"),
            ("    return total\n", "    return total\n    after()\n"),
            (
                "    total = count\n",
                "    \"\"\"Counts.\"\"\"\n    total = count\n",
            ),
            (
                "        done = 1\n",
                "        done = 2\n        more = done\n",
            ),
            (
                "    total = count\n",
                "    for one in count:\n        after()\n    total = count\n",
            ),
        ] {
            assert_eq!(both_ways(written, edited), [true, true], "{edited}");
        }
    }

    #[test]
    fn a_number_alias_return_stays_inside_the_edited_body() {
        let before = "def use():\n    done = 1\n    return done\n";
        let after = "def use():\n    done = 2\n    return done\n";
        assert!(edit(before, after).is_some());
        assert!(edit(after, before).is_some());
    }

    #[test]
    fn the_shift_starts_in_the_body_and_moves_what_follows() {
        let after = SOURCE.replacen(
            "    total = count\n",
            "    more = 2\n    total = count\n",
            1,
        );
        let found = edit(SOURCE, &after).expect("a body edit");
        let (old, new) = found.bodies();
        assert!(old.start <= found.shift().prefix() && found.shift().prefix() <= old.end);
        assert_eq!(new.end - old.end, 13);
    }

    #[test]
    fn an_edit_of_what_another_file_can_read_is_none() {
        for (written, edited) in [
            // What a member holds, by its value, a new write, and the name the value reads.
            ("self.part = part", "self.part = LIMIT"),
            ("        done = 1\n", "        self.done = 1\n"),
            (
                "        self.part = part\n",
                "        part = LIMIT\n        self.part = part\n",
            ),
            (
                "        self.part = part\n",
                "        for one in part:\n            self.part = part\n",
            ),
            // Names of the module, bound from inside or hidden inside.
            (
                "    total = count\n",
                "    global LIMIT\n    LIMIT = count\n    total = count\n",
            ),
            (
                "    total = count\n",
                "    global __all__\n    __all__ = ['make']\n    total = count\n",
            ),
            ("    total = count\n", "    os = 1\n    total = count\n"),
            ("    total = count\n", "    len = 1\n    total = count\n"),
            // What a function returns, by its value and by the name the value reads.
            ("    return total\n", "    return count\n"),
            ("    return total\n", "    yield 1\n    return total\n"),
            (
                "    return total\n",
                "    if count:\n        return 1\n    return total\n",
            ),
            (
                "    return total\n",
                "    try:\n        return total\n    finally:\n        return\n",
            ),
            ("    total = count\n", "    total = count + 1\n"),
            (
                "    total = count\n",
                "    for total in count:\n        after()\n",
            ),
            // What a list of the module holds.
            (
                "    total = count\n",
                "    ROWS.append(count)\n    total = count\n",
            ),
            // Declarations in the body.
            (
                "    total = count\n",
                "    def total():\n        return 1\n\n",
            ),
            (
                "    total = count\n",
                "    class Total:\n        part = 1\n\n    total = count\n",
            ),
            // Outside every body.
            ("def make(count):", "def make(count, more):"),
            ("def make(count):", "def make(count) -> int:"),
            ("def make(count):", "@after\ndef make(count):"),
            ("LIMIT = 1\n", "LIMIT = 2\n"),
            (
                "LIMIT = 1\n",
                "if os:\n    LIMIT = 1\nelse:\n    LIMIT = None\n",
            ),
        ] {
            assert_eq!(both_ways(written, edited), [false, false], "{edited}");
        }
    }

    /// The method of a class in a body can state what a member of that class holds.
    #[test]
    fn a_class_in_a_body_stands_as_it_is() {
        let source = "def make():\n    class Inner:\n        def fill(self, part):\n            \
                      self.part = part\n            return 1\n\n    return Inner()\n";
        let member = source.replacen("self.part = part", "self.other = part", 1);
        assert_eq!(edit(source, &member), None);
        let below = source.replacen("    return Inner()", "    done = 1\n    return Inner()", 1);
        assert!(edit(source, &below).is_some());
    }

    /// A decorator above a class in a body states how that class is constructed.
    #[test]
    fn the_decorator_of_a_class_in_a_body_is_held() {
        let source = "def make():\n    from dataclasses import dataclass\n\n    @dataclass\n    \
                      class Inner:\n        size: int\n\n    return Inner\n";
        let other = source.replacen(
            "from dataclasses import dataclass",
            "from functools import cache as dataclass",
            1,
        );
        assert_eq!(edit(source, &other), None);
        assert_eq!(edit(&other, source), None);
    }

    /// The second name holds a sign that joins two letters and is none itself.
    #[test]
    fn a_name_with_marks_is_one_name() {
        for name in ["held", "\u{915}\u{94d}\u{92f}"] {
            let source = format!(
                "class Shape:\n    def __init__(self, one, two):\n        {name} = one\n        \
                 self.part = {name}\n"
            );
            assert!(!facts(&source).has_errors(), "{name}");
            let other = source.replacen("= one", "= two", 1);
            assert_eq!(edit(&source, &other), None, "{name}");
        }
    }

    /// The inner function runs between the check and the write that reads the checked name.
    #[test]
    fn a_checked_name_is_held_where_a_binding_reaches_it() {
        let source = "class Shape:\n    def __init__(self, part):\n        \
                      if not isinstance(part, int):\n            return\n\n        \
                      def inner():\n            return 1\n\n        self.part = part\n";
        let own = source.replacen("return 1", "part = 1\n            return part", 1);
        assert!(edit(source, &own).is_some());
        assert!(edit(&own, source).is_some());
        for bound in [
            source.replacen("return 1", "nonlocal part\n            part = 1", 1),
            source.replacen(
                "        self.part",
                "        part = 1\n        self.part",
                1,
            ),
            source.replacen(
                "        self.part",
                "        del part\n        self.part",
                1,
            ),
        ] {
            assert_eq!(edit(source, &bound), None, "{bound}");
            assert_eq!(edit(&bound, source), None, "{bound}");
        }
    }

    /// A `None` that no longer stands beside the import replaces it.
    #[test]
    fn the_branch_of_a_none_is_held() {
        let source = "def make():\n    try:\n        from parts import One\n    \
                      except ImportError:\n        One = None\n    return One()\n";
        let other = source.replacen("        One = None", "        pass\n    One = None", 1);
        assert_eq!(edit(source, &other), None);
        assert_eq!(edit(&other, source), None);
        let longer = source.replacen(
            "        One = None",
            "        print()\n        One = None",
            1,
        );
        assert!(edit(source, &longer).is_some());
    }

    /// The checked class is a name of the body, which another file reads through the member.
    #[test]
    fn the_class_a_check_asks_for_is_held() {
        let source = "class Shape:\n    def __init__(self, part):\n        \
                      from parts import One as Part\n        \
                      if isinstance(part, Part):\n            self.part = part\n";
        let other = source.replacen("import One", "import Two", 1);
        assert_eq!(edit(source, &other), None);
        assert_eq!(edit(&other, source), None);
        let unread = source.replacen("self.part = part", "part.leaf()", 1);
        let other = unread.replacen("import One", "import Two", 1);
        assert!(edit(&unread, &other).is_some());
    }

    /// Whether the binding runs before the next read depends on the loop that holds both.
    #[test]
    fn a_loop_is_held_where_a_checked_name_is_written_and_bound() {
        let source = "class Shape:\n    def __init__(self, part, rows):\n        \
                      if not isinstance(part, int):\n            return\n        \
                      for row in rows:\n            self.part = part\n            part = row\n";
        for other in [
            source.replacen(
                "            self.part",
                "            if not isinstance(part, int):\n                break\n            self.part",
                1,
            ),
            source.replacen("            part = row", "        part = row", 1),
            source.replacen("            part = row", "        else:\n            part = row", 1),
        ] {
            assert_eq!(edit(source, &other), None, "{other}");
            assert_eq!(edit(&other, source), None, "{other}");
        }
    }

    /// Another file gets the result of an inner function when the outer one returns it.
    #[test]
    fn the_result_of_an_inner_function_is_held_where_a_value_names_it() {
        let unread = "def make():\n    def inner():\n        return One()\n\n    \
                      inner()\n    return 1\n";
        let read = unread.replacen("return 1\n", "return inner()\n", 1);
        for (source, is_body_edit) in [(unread, true), (&*read, false)] {
            let other = source.replacen("return One()", "return Two()", 1);
            assert_eq!(edit(source, &other).is_some(), is_body_edit, "{source}");
            assert_eq!(edit(&other, source).is_some(), is_body_edit, "{source}");
        }
    }

    /// A result without a class gives another file nothing, by whatever name it is returned.
    #[test]
    fn a_returned_name_without_a_class_is_read_by_the_body_alone() {
        let made = "    if one:\n        return One()\n";
        for (written, edited, is_body_edit) in [
            ("    return 1\n", "    done = 1\n    return done\n", true),
            (
                "    done = 1\n    return done\n",
                "    other = one + 1\n    return other\n",
                true,
            ),
            (
                "    return 1\n",
                "    done = One()\n    return done\n",
                false,
            ),
            ("    return 1\n", "    return one\n", true),
            ("    return ONE\n", "    return TWO\n", false),
            (
                made,
                &format!("{made}    done = 1\n    return done\n"),
                false,
            ),
            (
                "    done = 1\n    return done\n",
                "    done = 1\n    if isinstance(done, One):\n        return done\n",
                false,
            ),
        ] {
            let [before, after] = [written, edited]
                .map(|body| format!("from one import One\n\n\ndef make(one):\n{body}"));
            assert_eq!(edit(&before, &after).is_some(), is_body_edit, "{edited}");
            assert_eq!(edit(&after, &before).is_some(), is_body_edit, "{edited}");
        }
    }

    #[test]
    fn a_space_of_any_kind_ends_a_name() {
        let mut names = Names::default();
        names.add(Some("'held\u{a0}'"));
        assert!(names.hold("held"));
    }

    #[test]
    fn a_source_with_errors_has_no_body_edit() {
        let broken = SOURCE.replacen("total = count", "total = = count", 1);
        assert_eq!(edit(SOURCE, &broken), None);
        assert_eq!(edit(&broken, SOURCE), None);
    }
}
