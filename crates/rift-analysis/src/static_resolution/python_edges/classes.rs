//! Captured Python class order and member lookup.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, PoisonError, RwLock};

use rift_protocol::read::SymbolKind;

use super::super::replay::python::{Base, ClassBases};
use super::super::{Binding, File, Index, Target, Work};
use super::lookups::Receiver;
use super::star_imports::StarName;
use super::{Lookup, Value, edge_python_binding};
use rift_syntax::{
    ByteRange, PythonBuiltin, PythonKeyword, PythonModule, PythonName, PythonResult, StaticBinding,
    StaticBindingKind, SyntaxSymbol,
};

/// Classes the Python `builtins` module provides, which a module may name without binding.
const BUILTIN_CLASSES: [&str; 96] = [
    PythonBuiltin::ArithmeticError.as_str(),
    PythonBuiltin::AssertionError.as_str(),
    PythonBuiltin::AttributeError.as_str(),
    PythonBuiltin::BaseException.as_str(),
    PythonBuiltin::BaseExceptionGroup.as_str(),
    PythonBuiltin::BlockingIOError.as_str(),
    PythonBuiltin::BrokenPipeError.as_str(),
    PythonBuiltin::BufferError.as_str(),
    PythonBuiltin::BytesWarning.as_str(),
    PythonBuiltin::ChildProcessError.as_str(),
    PythonBuiltin::ConnectionAbortedError.as_str(),
    PythonBuiltin::ConnectionError.as_str(),
    PythonBuiltin::ConnectionRefusedError.as_str(),
    PythonBuiltin::ConnectionResetError.as_str(),
    PythonBuiltin::DeprecationWarning.as_str(),
    PythonBuiltin::EOFError.as_str(),
    PythonBuiltin::EncodingWarning.as_str(),
    PythonBuiltin::EnvironmentError.as_str(),
    PythonBuiltin::Exception.as_str(),
    PythonBuiltin::ExceptionGroup.as_str(),
    PythonBuiltin::FileExistsError.as_str(),
    PythonBuiltin::FileNotFoundError.as_str(),
    PythonBuiltin::FloatingPointError.as_str(),
    PythonBuiltin::FutureWarning.as_str(),
    PythonBuiltin::GeneratorExit.as_str(),
    PythonBuiltin::IOError.as_str(),
    PythonBuiltin::ImportError.as_str(),
    PythonBuiltin::ImportWarning.as_str(),
    PythonBuiltin::IndentationError.as_str(),
    PythonBuiltin::IndexError.as_str(),
    PythonBuiltin::InterruptedError.as_str(),
    PythonBuiltin::IsADirectoryError.as_str(),
    PythonBuiltin::KeyError.as_str(),
    PythonBuiltin::KeyboardInterrupt.as_str(),
    PythonBuiltin::LookupError.as_str(),
    PythonBuiltin::MemoryError.as_str(),
    PythonBuiltin::ModuleNotFoundError.as_str(),
    PythonBuiltin::NameError.as_str(),
    PythonBuiltin::NotADirectoryError.as_str(),
    PythonBuiltin::NotImplementedError.as_str(),
    PythonBuiltin::OSError.as_str(),
    PythonBuiltin::OverflowError.as_str(),
    PythonBuiltin::PendingDeprecationWarning.as_str(),
    PythonBuiltin::PermissionError.as_str(),
    PythonBuiltin::ProcessLookupError.as_str(),
    PythonBuiltin::PythonFinalizationError.as_str(),
    PythonBuiltin::RecursionError.as_str(),
    PythonBuiltin::ReferenceError.as_str(),
    PythonBuiltin::ResourceWarning.as_str(),
    PythonBuiltin::RuntimeError.as_str(),
    PythonBuiltin::RuntimeWarning.as_str(),
    PythonBuiltin::StopAsyncIteration.as_str(),
    PythonBuiltin::StopIteration.as_str(),
    PythonBuiltin::SyntaxError.as_str(),
    PythonBuiltin::SyntaxWarning.as_str(),
    PythonBuiltin::SystemError.as_str(),
    PythonBuiltin::SystemExit.as_str(),
    PythonBuiltin::TabError.as_str(),
    PythonBuiltin::TimeoutError.as_str(),
    PythonBuiltin::TypeError.as_str(),
    PythonBuiltin::UnboundLocalError.as_str(),
    PythonBuiltin::UnicodeDecodeError.as_str(),
    PythonBuiltin::UnicodeEncodeError.as_str(),
    PythonBuiltin::UnicodeError.as_str(),
    PythonBuiltin::UnicodeTranslateError.as_str(),
    PythonBuiltin::UnicodeWarning.as_str(),
    PythonBuiltin::UserWarning.as_str(),
    PythonBuiltin::ValueError.as_str(),
    PythonBuiltin::Warning.as_str(),
    PythonBuiltin::ZeroDivisionError.as_str(),
    PythonBuiltin::Bool.as_str(),
    PythonBuiltin::Bytearray.as_str(),
    PythonBuiltin::Bytes.as_str(),
    PythonName::Classmethod.as_str(),
    PythonBuiltin::Complex.as_str(),
    PythonBuiltin::Dict.as_str(),
    PythonBuiltin::Enumerate.as_str(),
    PythonBuiltin::Filter.as_str(),
    PythonBuiltin::Float.as_str(),
    PythonBuiltin::Frozenset.as_str(),
    PythonBuiltin::Int.as_str(),
    PythonBuiltin::List.as_str(),
    PythonBuiltin::Map.as_str(),
    PythonBuiltin::Memoryview.as_str(),
    PythonBuiltin::Object.as_str(),
    PythonName::Property.as_str(),
    PythonBuiltin::Range.as_str(),
    PythonBuiltin::Reversed.as_str(),
    PythonBuiltin::Set.as_str(),
    PythonBuiltin::Slice.as_str(),
    PythonName::Staticmethod.as_str(),
    PythonBuiltin::Str.as_str(),
    PythonBuiltin::Super.as_str(),
    PythonBuiltin::Tuple.as_str(),
    PythonBuiltin::Type.as_str(),
    PythonBuiltin::Zip.as_str(),
];

/// Modules that provide the typing names.
pub(super) const TYPING_MODULES: [PythonModule; 2] =
    [PythonModule::Typing, PythonModule::TypingExtensions];

/// Whether an object stated as the builtin `name` is none of a class of the project. Every
/// object is one of `object`, so that tells nothing.
fn states_builtin(name: &str) -> bool {
    !PythonBuiltin::Object.matches(name) && BUILTIN_CLASSES.binary_search(&name).is_ok()
}

fn typing_name(qualified: &str, expected: PythonKeyword) -> bool {
    qualified.rsplit_once('.').is_some_and(|(module, name)| {
        expected.matches(name)
            && PythonModule::parse(module).is_some_and(|module| TYPING_MODULES.contains(&module))
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ClassKey<'source> {
    Declaration(&'source str, &'source str),
    Object,
    Generic,
    /// A base declared outside the selected sources, named by its written base expression.
    /// Its own ancestors are outside the selected sources too.
    External(&'source str, u64),
}

impl ClassKey<'_> {
    fn blocks_member(self, name: &str) -> bool {
        match self {
            // Generic's private and special members have no declaration in the selected sources.
            Self::Generic => name.starts_with('_'),
            // Any member may be declared by a class outside the selected sources.
            Self::External(..) => true,
            Self::Object | Self::Declaration(..) => false,
        }
    }
}

/// Workers share the class orders of one publication through this many locks.
const SHARDS: usize = 16;

/// The class orders one publication derived, by the address of the row that holds the bases
/// of the class. The rows keep their place while the publication resolves its files.
#[derive(Default)]
pub(in crate::static_resolution) struct ClassOrders {
    held: [RwLock<HashMap<usize, Arc<HeldOrder>>>; SHARDS],
}

impl ClassOrders {
    fn shard(&self, address: usize) -> &RwLock<HashMap<usize, Arc<HeldOrder>>> {
        &self.held[(address >> 4) % SHARDS]
    }

    fn get(&self, address: usize) -> Option<Arc<HeldOrder>> {
        let shard = self.shard(address).read();
        let held = shard.unwrap_or_else(PoisonError::into_inner);
        held.get(&address).map(Arc::clone)
    }

    fn insert(&self, address: usize, order: &Arc<HeldOrder>) {
        let shard = self.shard(address).write();
        let mut held = shard.unwrap_or_else(PoisonError::into_inner);
        held.insert(address, Arc::clone(order));
    }
}

/// The order of one class.
struct HeldOrder {
    steps: usize,
    /// The classes of the order, the class itself first.
    classes: Vec<HeldClass>,
    complete: bool,
    /// The file and the name of every class whose bases decide the order. A step that reads
    /// the order asks for each of them.
    ancestry: Vec<(Box<str>, Box<str>)>,
}

impl HeldOrder {
    fn classes(&self) -> impl Iterator<Item = ClassKey<'_>> {
        self.classes.iter().map(|class| match class {
            HeldClass::Declared(path, name) => ClassKey::Declaration(path, name),
            HeldClass::Object => ClassKey::Object,
            HeldClass::Generic => ClassKey::Generic,
            HeldClass::External(path, start) => ClassKey::External(path, *start),
        })
    }
}

/// A class key that outlives the tables it was read from.
enum HeldClass {
    Declared(Box<str>, Box<str>),
    Object,
    Generic,
    External(Box<str>, u64),
}

impl From<ClassKey<'_>> for HeldClass {
    fn from(class: ClassKey<'_>) -> Self {
        match class {
            ClassKey::Declaration(path, name) => Self::Declared(path.into(), name.into()),
            ClassKey::Object => Self::Object,
            ClassKey::Generic => Self::Generic,
            ClassKey::External(path, start) => Self::External(path.into(), start),
        }
    }
}

type Orders<'source> = HashMap<ClassKey<'source>, ClassOrder<'source>>;

struct ClassOrder<'source> {
    classes: OrderedClasses<'source>,
    complete: bool,
}

/// The classes of one order, the class itself first.
enum OrderedClasses<'source> {
    /// No order satisfies the bases of this class or one of its ancestors.
    Invalid,
    /// The class, then the order of its only base.
    Inherited(ClassKey<'source>),
    /// Insert the mixin before the first shared ancestor, or before the
    /// other base when it occurs first in the list of direct bases.
    Mixin {
        base: ClassKey<'source>,
        mixin: ClassKey<'source>,
        before: ClassKey<'source>,
    },
    Merged(Vec<ClassKey<'source>>),
}

impl Base {
    /// The class this base of a class in the file at `path` names.
    fn key<'rows>(&'rows self, path: &'rows str) -> ClassKey<'rows> {
        match self {
            Self::Declared(path, name) => ClassKey::Declaration(path, name),
            Self::Object => ClassKey::Object,
            Self::Generic => ClassKey::Generic,
            Self::External(start) => ClassKey::External(path, *start),
        }
    }
}

impl From<ClassKey<'_>> for Base {
    /// An external base is written in the file of the class that names it.
    fn from(class: ClassKey<'_>) -> Self {
        match class {
            ClassKey::Declaration(path, name) => Self::Declared(path.into(), name.into()),
            ClassKey::Object => Self::Object,
            ClassKey::Generic => Self::Generic,
            ClassKey::External(_, start) => Self::External(start),
        }
    }
}

impl<'source> ClassOrder<'source> {
    fn inherited(base: ClassKey<'source>, complete: bool) -> Self {
        Self {
            classes: OrderedClasses::Inherited(base),
            complete,
        }
    }

    fn merged(classes: Vec<ClassKey<'source>>, complete: bool) -> Self {
        Self {
            classes: OrderedClasses::Merged(classes),
            complete,
        }
    }

    fn partial(class: ClassKey<'source>) -> Self {
        Self::merged(vec![class], false)
    }

    fn invalid() -> Self {
        Self {
            classes: OrderedClasses::Invalid,
            complete: false,
        }
    }
}

/// The classes of the order of `class`, reading the order of a declared class with
/// `order_of`. An order inherits only orders established before it, so the walk ends.
fn ordered<'orders, 'source: 'orders>(
    order_of: impl Fn(&'source str, &'source str) -> Option<&'orders ClassOrder<'source>>,
    class: ClassKey<'source>,
) -> impl Iterator<Item = ClassKey<'source>> {
    let mut inherited = Some(class);
    let mut before = HashMap::<_, Vec<_>>::new();
    let mut postponed = Vec::new();
    let mut merged: &[ClassKey<'source>] = &[];
    std::iter::from_fn(move || {
        let mut class = if let Some(next) = postponed.pop() {
            next
        } else if let Some((head, rest)) = merged.split_first() {
            merged = rest;
            *head
        } else {
            let class = inherited.take()?;
            match class {
                ClassKey::Declaration(path, name) => match &order_of(path, name)?.classes {
                    OrderedClasses::Invalid => {}
                    OrderedClasses::Inherited(base) => inherited = Some(*base),
                    OrderedClasses::Mixin {
                        base,
                        mixin,
                        before: at,
                    } => {
                        inherited = Some(*base);
                        before.entry(*at).or_default().push(*mixin);
                    }
                    OrderedClasses::Merged(classes) => {
                        let (_, rest) = classes.split_first()?;
                        merged = rest;
                    }
                },
                ClassKey::Generic | ClassKey::External(..) => inherited = Some(ClassKey::Object),
                ClassKey::Object => {}
            }
            class
        };
        while let Some(mixin) = before.get_mut(&class).and_then(Vec::pop) {
            postponed.push(class);
            class = mixin;
        }
        Some(class)
    })
}

fn key(target: Target<'_>) -> ClassKey<'_> {
    ClassKey::Declaration(
        target.file.path.as_str(),
        target.symbol.qualified_name.as_str(),
    )
}

impl<'source> Value<'source> {
    /// The classes the value is known to be an instance of.
    fn classes(&self) -> Vec<Target<'source>> {
        match self {
            Self::Instance(class) => vec![*class],
            Self::Checked { class, checked } => {
                std::iter::once(class).chain(checked).copied().collect()
            }
            Self::NoClass | Self::Symbol(_) | Self::Member { .. } | Self::Module(_) => Vec::new(),
        }
    }
}

/// Where one binding of a name outside the selected sources leads.
enum ExternalBinding<'index, 'source> {
    /// A module outside the selected sources.
    Outside,
    /// The name a module of the selected sources re-exports.
    Reexport(&'index File<'source>, &'index str),
}

impl<'source> Index<'source> {
    /// The order of `class`, derived from the bases that the class and its ancestors name.
    /// Every step asks for those bases, whether or not another one derived the order before.
    fn python_class_order(
        &self,
        class: Target<'source>,
        work: &mut Work,
    ) -> Option<Arc<HeldOrder>> {
        let start = work.python_reads.order_steps;
        let before = work.python_reads.refusals;
        let order = self.build_order(class, work);
        if work.python_reads.refusals.cuts != before.cuts {
            work.scratch.refuse(
                class.file.path.as_str(),
                &class.symbol.name,
                ORDER_STEPS_MAX,
                "steps",
            );
        }
        if work.python_depth == 0 {
            work.python_reads.order_steps = start;
            work.python_reads.refusals = before;
        }
        order
    }

    fn build_order(&self, class: Target<'source>, work: &mut Work) -> Option<Arc<HeldOrder>> {
        let start = work.used;
        let path = class.file.path.as_str();
        let name = class.symbol.qualified_name.as_str();
        let address = std::ptr::from_ref(self.python.class_bases(path, name)?).addr();
        if let Some(held) = self.python_orders.get(address) {
            order_steps(work, held.steps)?;
            for (path, name) in &held.ancestry {
                self.python.class_bases(path, name);
            }
            return Some(held);
        }
        let mut pending = Bases::new();
        let mut visited = HashSet::new();
        let mut ancestry = Vec::new();
        let mut reached = vec![(path, name)];
        while let Some((path, name)) = reached.pop() {
            order_steps(work, 1)?;
            if !visited.insert((path, name)) {
                continue;
            }
            ancestry.push((path, name));
            let Some(row) = self.python.class_bases(path, name) else {
                continue;
            };
            order_steps(work, row.bases.len())?;
            let bases = row.bases.iter().map(|base| Some(base.as_ref()?.key(path)));
            let bases = bases.collect::<Vec<_>>();
            for base in bases.iter().flatten() {
                if let ClassKey::Declaration(path, name) = *base {
                    reached.push((path, name));
                }
            }
            pending.insert(ClassKey::Declaration(path, name), bases);
        }
        let mut orders = HashMap::from([
            (
                ClassKey::Object,
                ClassOrder::merged(vec![ClassKey::Object], true),
            ),
            (
                ClassKey::Generic,
                ClassOrder::inherited(ClassKey::Object, true),
            ),
        ]);
        // A cache hit pays the same cost, regardless of which worker built the order.
        order_classes(pending, &mut orders, work)?;
        let order_of = |path, name| orders.get(&ClassKey::Declaration(path, name));
        let mut classes = Vec::new();
        for entry in ordered(order_of, ClassKey::Declaration(path, name)) {
            order_steps(work, 1)?;
            classes.push(HeldClass::from(entry));
        }
        let held = Arc::new(HeldOrder {
            steps: work.used.saturating_sub(start),
            classes,
            complete: order_of(path, name)?.complete,
            ancestry: ancestry
                .into_iter()
                .map(|(path, name)| (path.into(), name.into()))
                .collect(),
        });
        if !self.python.limited || held.complete {
            self.python_orders.insert(address, &held);
        }
        Some(held)
    }

    /// Whether `ancestor` is `class` or one of the classes it inherits.
    pub(super) fn python_inherits(
        &self,
        class: Target<'source>,
        ancestor: Target<'source>,
        work: &mut Work,
    ) -> bool {
        key(class) == key(ancestor)
            || self
                .python_class_order(class, work)
                .is_some_and(|order| order.classes().any(|class| class == key(ancestor)))
    }

    /// The bases each class of `file` names. The last contribution of a class states them.
    pub(in crate::static_resolution) fn python_bases(
        &self,
        file: &File<'source>,
        work: &mut Work,
    ) -> Vec<ClassBases> {
        let mut heritage = BTreeMap::<ByteRange, Vec<ByteRange>>::new();
        for edge in file.facts.heritage_edges() {
            work.charge();
            heritage.entry(edge.from).or_default().push(edge.target);
        }
        let mut classes = BTreeMap::new();
        for symbol in file.document.facts.symbols() {
            work.charge();
            if !symbol.kinds.contains(&SymbolKind::Constructible) {
                continue;
            }
            let written = symbol.name_range.and_then(|name| heritage.get(&name));
            let bases = if file.python_class_unread(symbol) {
                // Unread text can hold a member that hides the inherited one.
                vec![None]
            } else {
                self.python_class_bases(file, written, work)
            };
            classes.insert(symbol.qualified_name.as_str(), bases);
        }
        classes
            .into_iter()
            .map(|(class, bases)| ClassBases {
                class: class.into(),
                bases: bases.into_iter().map(|base| base.map(Base::from)).collect(),
            })
            .collect()
    }

    fn python_class_bases(
        &self,
        file: &File<'source>,
        written: Option<&Vec<ByteRange>>,
        work: &mut Work,
    ) -> Vec<Option<ClassKey<'source>>> {
        let mut bases = Vec::new();
        for &range in written.into_iter().flatten() {
            work.charge();
            let attempt = crate::resolution_budget::Lookup::start();
            let library = self.python_library_name(file, range, work);
            let base = if library
                .as_deref()
                .is_some_and(|name| typing_name(name, PythonKeyword::Generic))
            {
                Some(ClassKey::Generic)
            } else if let Some(base) = self.edge_python_base(file, range, work) {
                Some(key(base))
            } else {
                self.python_external_base(file, range, library.as_deref(), work)
            };
            bases.push(if attempt.refused() { None } else { base });
        }
        bases
    }

    /// The class an external base expression names. The builtin `object` has one shared key.
    fn python_external_base(
        &self,
        file: &File<'source>,
        range: ByteRange,
        library: Option<&str>,
        work: &mut Work,
    ) -> Option<ClassKey<'source>> {
        let text = file.text(range)?;
        // A subscripted or called base can supply other bases through `__mro_entries__`; the
        // captured base range holds only the name before its subscript or arguments.
        let applied = usize::try_from(range.end)
            .ok()
            .and_then(|end| file.document.source.get(end..))
            .is_none_or(|rest| rest.trim_start().starts_with(['[', '(']));
        let named = !applied
            && text.split('.').map(str::trim).all(|part| {
                !part.is_empty() && part.chars().all(|c| c == '_' || c.is_alphanumeric())
            });
        let mut parts = text.split('.').map(str::trim);
        let name = parts.next().filter(|_| named)?;
        if library.is_some_and(|text| PythonKeyword::BuiltinsObject.matches(text))
            || (PythonBuiltin::Object.matches(text)
                && matches!(
                    self.python_binding(file, name, range.start, work),
                    Binding::Missing
                ))
        {
            return Some(ClassKey::Object);
        }
        let dotted = parts.next().is_some();
        self.python_external_name(file, name, range.start, dotted, work)
            .then_some(ClassKey::External(file.document.path.as_str(), range.start))
    }

    /// Whether every binding the name reaches is one outside the selected sources. A name of
    /// one file is read once, and reaching it again establishes nothing.
    fn python_external_name<'index>(
        &'index self,
        file: &'index File<'source>,
        name: &'index str,
        position: u64,
        dotted: bool,
        work: &mut Work,
    ) -> bool {
        let mut visited = BTreeSet::new();
        // A name a module re-exports is read once the module has run.
        let mut pending = vec![(file, name, Some(position))];
        while let Some((file, name, position)) = pending.pop() {
            if !visited.insert((file.document.path.as_str(), name)) {
                return false;
            }
            if position.map_or_else(|| file.python_module_unread(), |at| file.blocked(at)) {
                return false;
            }
            // A binding of an inner scope around the read hides the star imports.
            let inner = position.is_some_and(|position| {
                file.python_bindings(name).any(|binding| {
                    binding.scope.contains(position) && !file.python_module_binding(binding)
                })
            });
            let star = match position {
                _ if inner => StarName::None,
                Some(position) => self.python_star(file, name, position, work),
                None => self.python_star_export(file, name, work),
            };
            match star {
                StarName::None => {}
                StarName::Module(module) => {
                    pending.push((module, name, None));
                    continue;
                }
                StarName::Unknown => return false,
            }
            let bindings = match position {
                Some(_) => file.python_bindings(name).collect(),
                // Another file gets what the module holds, no local name of a function.
                None => file.python_held_bindings(name),
            };
            if bindings.is_empty() {
                // Python resolves a name no scope binds among the builtins.
                if dotted || BUILTIN_CLASSES.binary_search(&name).is_err() {
                    return false;
                }
                continue;
            }
            for binding in bindings {
                match self.python_external_binding(file, binding, work) {
                    Some(ExternalBinding::Outside) => {}
                    Some(ExternalBinding::Reexport(file, name)) => pending.push((file, name, None)),
                    None => return false,
                }
            }
        }
        true
    }

    /// Where one binding of a name outside the selected sources leads. `None` for any other
    /// binding.
    fn python_external_binding<'index>(
        &'index self,
        file: &'index File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<ExternalBinding<'index, 'source>> {
        let outside = |module: &str| {
            let absent = self.module_value(module).is_none();
            absent.then_some(ExternalBinding::Outside)
        };
        match binding.kind {
            StaticBindingKind::PythonModule { module } => {
                outside(file.text(module)?.split('.').next()?)
            }
            StaticBindingKind::PythonImport { module, export } => {
                let module = super::written_module(file, file.text(module)?)?;
                let Some(export) = export.and_then(|export| file.text(export)) else {
                    return outside(&module);
                };
                let Some(path) = self.python.module_path(&module) else {
                    outside(&module)?;
                    return outside(&format!("{module}.{export}"));
                };
                // A module of the selected sources re-exports a binding it holds.
                let source = self.python_export_file(self.files.names(path)?, export, work)?;
                let is_held = source.python_module_binds(export)
                    || matches!(
                        self.python_star_export(source, export, work),
                        StarName::Module(_)
                    );
                is_held.then_some(ExternalBinding::Reexport(source, export))
            }
            _ => None,
        }
    }

    /// Whether the expression at `range` names `expected` of `typing` or `typing_extensions`,
    /// imported by name or read through the module.
    pub(super) fn python_typing_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        expected: PythonKeyword,
        work: &mut Work,
    ) -> bool {
        self.python_library_name(file, range, work)
            .is_some_and(|qualified| typing_name(&qualified, expected))
    }

    /// The module path and name the dotted expression at `range` reads from a module outside
    /// the selected sources, imported by name or read through the module.
    pub(super) fn python_library_name(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<String> {
        let text = file.text(range)?;
        let mut names = text.split('.').map(str::trim);
        let name = names.next()?;
        let binding = edge_python_binding(self, file, name, range.start, work)?;
        let mut qualified = match binding.kind {
            StaticBindingKind::PythonImport { module, export } => {
                let mut path = vec![file.text(module)?];
                if let Some(export) = export {
                    path.push(file.text(export)?);
                }
                path
            }
            // Importing a dotted path binds its first component.
            StaticBindingKind::PythonModule { .. } => vec![name],
            _ => return None,
        };
        qualified.extend(names);
        let qualified = qualified.join(".");
        let (module, _) = qualified.rsplit_once('.')?;
        let local = std::iter::successors(Some(module), |module| {
            module.rsplit_once('.').map(|(parent, _)| parent)
        })
        .any(|module| self.python.names_module(module));
        (!local && !qualified.starts_with('.')).then_some(qualified)
    }

    pub(super) fn python_member_value(
        &self,
        receiver: Value<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let receiver = self.python_receiver(receiver, work)?;
        let instance = matches!(receiver, Value::Instance(_));
        let class = match receiver {
            Value::Symbol(class) | Value::Instance(class) => class,
            // Python finds a member of the class before one of the classes checks added.
            Value::Checked { class, checked } => {
                let class = std::iter::once(class).chain(checked).find(|class| {
                    self.python_own_member(*class, name, work).is_some()
                        || self.python_base_member(*class, name, work).is_some()
                })?;
                return self.python_member_value(Value::Instance(class), name, work);
            }
            Value::NoClass | Value::Member { .. } | Value::Module(_) => return None,
        };
        if class.symbol.kinds.contains(&SymbolKind::Module) {
            let file = self.files.declaring(class)?;
            return self.export_value(file, name, work);
        }
        let member = match self.python_own_slot(class, name, work).ok()? {
            Some(target) => Some(target),
            None => self.python_base_member(class, name, work),
        };
        let assigned = member.is_some_and(|target| self.python_assigned_member(target));
        if member.is_some() && !assigned {
            if !self.python_member_slot_available(class, instance, name, member?, work) {
                return None;
            }
            if instance
                && let Some(declaration) = member
                && let Some(assigned) = self.python_property_result(declaration, work)
            {
                return Some(Value::Member {
                    declaration,
                    assigned,
                    class: None,
                });
            }
            return member.map(Value::Symbol);
        }
        let declaration = self
            .python_declared_base_member(class, name, work)
            .or(member)?;
        if !self.python_member_slot_available(class, instance, name, declaration, work) {
            return None;
        }
        let of = (instance && assigned).then_some(class);
        let assigned = member.filter(|own| of.is_some() || key(*own) != key(declaration));
        Some(match assigned {
            Some(assigned) => Value::Member {
                declaration,
                assigned,
                class: of,
            },
            None => Value::Symbol(declaration),
        })
    }

    fn python_assigned_member(&self, target: Target<'source>) -> bool {
        if target.symbol.kinds.contains(&SymbolKind::Callable) {
            return false;
        }
        let Some(file) = self.files.declaring(target) else {
            return false;
        };
        let Some(range) = target.symbol.name_range else {
            return false;
        };
        let Some(class) = target
            .symbol
            .container
            .as_deref()
            .and_then(|name| file.qualified_target(name))
            .filter(|container| container.symbol.kinds.contains(&SymbolKind::Constructible))
        else {
            return false;
        };
        file.enclosing_callable(range)
            .is_some_and(|caller| class.symbol.item_range.encloses(caller.symbol.item_range))
    }

    pub(super) fn python_slot_relation(
        &self,
        class: Target<'source>,
        written: Target<'source>,
        declaration: Target<'source>,
        instance: bool,
        work: &mut Work,
    ) -> Option<bool> {
        let order = self.python_class_order(class, work)?;
        let owner = declaration.symbol.container.as_deref()?;
        for ancestor in order.classes() {
            work.charge();
            if ancestor == key(written) {
                return Some(true);
            }
            if !instance && ancestor == ClassKey::Declaration(declaration.file.path.as_str(), owner)
            {
                return Some(false);
            }
        }
        order.complete.then_some(false)
    }

    /// Whether no method writes `name` to an instance of `class` through its own receiver.
    /// While the ancestors of `class` are not all known, any such write can be one.
    pub(super) fn python_instance_slot_available(
        &self,
        class: Target<'source>,
        name: &str,
        declaration: Target<'source>,
        work: &mut Work,
    ) -> bool {
        let order = self.python_class_order(class, work);
        let order = order.filter(|order| order.complete && declaration.symbol.container.is_some());
        let Some(order) = order else {
            return !self.python.names_instance_write(name);
        };
        order.classes().all(|ancestor| {
            work.charge();
            let ClassKey::Declaration(path, qualified) = ancestor else {
                return true;
            };
            !self.python.writes_instance(path, qualified, name)
        })
    }

    /// The member the class body of the nearest ancestor declares. An attribute a method
    /// assigns through its receiver belongs to the instance and declares none.
    pub(super) fn python_declared_base_member(
        &self,
        class: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.python_member_behind(class, class, name, work)
            .ok()
            .flatten()
    }

    /// The member that the class body of the nearest class behind `behind` declares, in the
    /// order of `class`.
    pub(super) fn python_member_behind(
        &self,
        class: Target<'source>,
        behind: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> Result<Option<Target<'source>>, ()> {
        if !self.python.names_member(name) && !self.python.names_member("*") {
            return Ok(None);
        }
        let Some(order) = self.python_class_order(class, work) else {
            return Ok(None);
        };
        let mut ancestors = order.classes();
        if !ancestors.any(|ancestor| ancestor == key(behind)) {
            return Ok(None);
        }
        for ancestor in ancestors {
            work.charge();
            if ancestor.blocks_member(name) {
                return Ok(None);
            }
            let ClassKey::Declaration(path, qualified) = ancestor else {
                continue;
            };
            // super starts after the named class. Only replacements in the
            // remaining search, up to and including the owner, can hide this slot.
            if self.python.writes(name).any(|(writer, range)| {
                work.charge();
                matches!(self.python_written_receiver(writer, range, work), Some(Value::Symbol(written)) if key(written) == ancestor)
            }) { return Err(()); }
            if !self.python.declares(path, qualified, name)
                && !self.python.declares(path, qualified, "*")
            {
                continue;
            }
            let base = self
                .files
                .names(path)
                .and_then(|file| file.qualified_target(qualified))
                .ok_or(())?;
            let Some(target) = self.python_own_slot(base, name, work)? else {
                continue;
            };
            if !self.python_assigned_member(target) {
                return Ok(Some(target));
            }
            if let Some(method) = self.python_method_slot(base, name, work) {
                return Ok(Some(method));
            }
            if self
                .files
                .declaring(base)
                .is_some_and(|file| python_slot_bindings(file, base, name).next().is_some())
            {
                return Err(());
            }
        }
        Ok(None)
    }

    /// The callable a class body declares under a name its methods assign too.
    fn python_method_slot(
        &self,
        class: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let file = self.files.declaring(class)?;
        let bindings = python_slot_bindings(file, class, name);
        let binding = self.python_binding_group(file, bindings, work)?;
        file.target_at(binding.name)?.callable()
    }

    /// The class or instance a value holds. An attribute that methods assign instances of
    /// different classes holds neither.
    pub(super) fn python_receiver(
        &self,
        value: Value<'source>,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let Some((target, class)) = self.python_attribute(&value) else {
            return self.python_held_value(value, work);
        };
        let called = self.python_attribute_receiver(target, class, work);
        work.python_written_first(called, |work| {
            let held = match Lookup::of(self.python_held_value(value.clone(), work)) {
                Lookup::Known(value) => value,
                other => return other,
            };
            let differs = held.classes().into_iter().any(|held| {
                work.python_comparison(|work| {
                    self.python_assigned_otherwise((target, class), held, work)
                })
            });
            // One of several classes is no certain one, but not certainly none either.
            if differs {
                Lookup::Unknown
            } else {
                Lookup::Known(held)
            }
        })
        .value()
    }

    /// The attribute that `value` is, when a method assigns it, and the class of the instance
    /// it is read from.
    fn python_attribute(
        &self,
        value: &Value<'source>,
    ) -> Option<(Target<'source>, Option<Target<'source>>)> {
        let (target, class) = match value {
            Value::Symbol(target) => (*target, None),
            Value::Member {
                assigned, class, ..
            } => (*assigned, *class),
            Value::NoClass | Value::Instance(_) | Value::Checked { .. } | Value::Module(_) => {
                return None;
            }
        };
        self.python_assigned_member(target)
            .then_some((target, class))
    }

    /// What the method that assigns `attribute` is called on for an instance of `class`.
    pub(super) fn python_attribute_receiver(
        &self,
        attribute: Target<'source>,
        class: Option<Target<'source>>,
        work: &mut Work,
    ) -> Option<Receiver> {
        if !self.python_assigned_member(attribute) {
            return None;
        }
        let file = self.files.declaring(attribute)?;
        let name = attribute.symbol.name_range?;
        let container = attribute.symbol.container.as_deref()?;
        let symbol = file
            .callables_containing(name.start, name.end)
            .into_iter()
            .flatten()
            .find(|method| method.container.as_deref() == Some(container))
            .or_else(|| file.callable_at(name.start, name.end))?;
        let method = Target {
            file: file.document,
            symbol,
        };
        self.python_method_receiver(method, file.qualified_target(container)?, class, work)
    }

    /// What `method`, which `declaring` declares, is called on for an instance of `class`.
    /// An explicitly known class stays known even when it declares the method.
    pub(in crate::static_resolution) fn python_method_receiver(
        &self,
        method: Target<'source>,
        declaring: Target<'source>,
        class: Option<Target<'source>>,
        work: &mut Work,
    ) -> Option<Receiver> {
        let range = declaring.symbol.item_range;
        let around = self
            .files
            .declaring(method)?
            .callables_containing(range.start, range.end)
            .into_iter()
            .flatten()
            .last();
        let within = around.map_or(method, |symbol| Target {
            file: method.file,
            symbol,
        });
        Some(work.python_reads.receiver(method, within, class))
    }

    /// Whether another assignment of an attribute without a written type holds an instance of
    /// a class other than `class`, for an instance of the class `of`.
    fn python_assigned_otherwise(
        &self,
        (target, of): (Target<'source>, Option<Target<'source>>),
        class: Target<'source>,
        work: &mut Work,
    ) -> bool {
        let Some(file) = self.files.declaring(target) else {
            return false;
        };
        let contributions = file.named(target.symbol.qualified_name.as_str());
        let value_of = |symbol: &SyntaxSymbol| {
            symbol
                .name_range
                .and_then(|name| file.python_values.get(&name.end))
        };
        if contributions.clone().any(|symbol| {
            matches!(
                value_of(symbol),
                Some(StaticBindingKind::PythonAnnotation { .. })
            )
        }) {
            return false;
        }
        contributions
            .filter(|symbol| symbol.name_range != target.symbol.name_range)
            .any(|symbol| {
                work.charge();
                let contribution = Target {
                    file: file.document,
                    symbol,
                };
                let called = self.python_attribute_receiver(contribution, of, work);
                let around = std::mem::replace(&mut work.python_called, called);
                let other = work.python_lookup(|work| {
                    self.python_held_value(Value::Symbol(contribution), work)
                });
                work.python_called = around;
                match other {
                    Some(Value::Instance(other)) => key(other) != key(class),
                    Some(Value::Checked {
                        class: other,
                        checked,
                    }) => std::iter::once(other)
                        .chain(checked)
                        .all(|other| key(other) != key(class)),
                    // A value without a class has none of the members read here.
                    Some(
                        Value::NoClass | Value::Symbol(_) | Value::Member { .. } | Value::Module(_),
                    )
                    | None => false,
                }
            })
    }

    /// The class or instance a value leads to through its assignments.
    fn python_held_value(&self, value: Value<'source>, work: &mut Work) -> Option<Value<'source>> {
        let around = work.python_called;
        let held = self.python_followed_value(value, work);
        work.python_called = around;
        held
    }

    fn python_followed_value(
        &self,
        mut value: Value<'source>,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        // Whether the written types behind the value have been read on their own.
        let mut is_stated = work.python_written || self.python_attribute(&value).is_some();
        let mut visited = BTreeSet::new();
        let mut passed = Vec::new();
        loop {
            work.charge();
            if let Value::Symbol(target) = value
                && let Some(class) = self.python_alias_class(target)
            {
                return work.python_lookup(|_| Some(Value::Symbol(class)));
            }
            let target = match value {
                Value::NoClass | Value::Instance(_) | Value::Checked { .. } => return Some(value),
                Value::Member { assigned, .. }
                    if assigned.symbol.kinds.contains(&SymbolKind::Constructible) =>
                {
                    return Some(Value::Instance(assigned));
                }
                Value::Symbol(target)
                | Value::Member {
                    assigned: target, ..
                } => target,
                Value::Module(_) => return self.value_target(value).map(Value::Symbol),
            };
            // An attribute an alias leads to is assigned by a method of its own.
            if !visited.is_empty()
                && let Some((attribute, class)) = self.python_attribute(&value)
            {
                work.python_called = self.python_attribute_receiver(attribute, class, work);
                if !is_stated {
                    is_stated = true;
                    let called = work.python_called;
                    let stated = work.python_written_first(called, |work| {
                        Lookup::of(self.python_followed_value(value.clone(), work))
                    });
                    if !matches!(stated, Lookup::Unknown) || work.python_reads.waits() {
                        return stated.value();
                    }
                }
            }
            if !visited.insert(key(target)) {
                return None;
            }
            if target.symbol.kinds.contains(&SymbolKind::Constructible)
                || target.symbol.kinds.contains(&SymbolKind::Module)
            {
                return Some(Value::Symbol(target));
            }
            let file = self.files.declaring(target)?;
            let assigned = *file.python_values.get(&target.symbol.name_range?.end)?;
            let given = self.python_assigned_value(file, assigned, work)?;
            passed.push(std::mem::replace(&mut value, given));
            if matches!(value, Value::NoClass) {
                // Each attribute on the way can hold what another assignment gives it.
                let mut attributes = passed.iter().filter_map(|read| self.python_attribute(read));
                let is_none = attributes.all(|read| self.python_assigned_none(read, work));
                return is_none.then_some(value);
            }
        }
    }

    /// Whether every other assignment of an attribute certainly gives no instance either, for
    /// an instance of the class `of`.
    pub(super) fn python_assigned_none(
        &self,
        (target, of): (Target<'source>, Option<Target<'source>>),
        work: &mut Work,
    ) -> bool {
        let Some(file) = self.files.declaring(target) else {
            return false;
        };
        let mut others = file
            .named(target.symbol.qualified_name.as_str())
            .filter(|symbol| symbol.name_range != target.symbol.name_range)
            .peekable();
        if others.peek().is_none() {
            return true;
        }
        let around = work.python_called;
        // A comparison inside another one is not made, and nothing is certain then.
        let is_none = work.python_comparison(|work| {
            others.all(|symbol| {
                work.charge();
                let assignment = Target {
                    file: file.document,
                    symbol,
                };
                let name = symbol.name_range;
                let Some(&assigned) = name.and_then(|name| file.python_values.get(&name.end))
                else {
                    return false;
                };
                work.python_called = self.python_attribute_receiver(assignment, of, work);
                let given = work.python_lookup(|work| {
                    let given = self.python_assigned_value(file, assigned, work)?;
                    self.python_receiver(given, work)
                });
                matches!(given, Some(Value::NoClass))
            })
        });
        work.python_called = around;
        is_none
    }

    /// What one assignment states for its name.
    pub(super) fn python_assigned_value(
        &self,
        file: &File<'source>,
        assigned: StaticBindingKind,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let class = match assigned {
            StaticBindingKind::PythonAnnotation { annotation } => {
                if let Some(class) = self.python_class_object_annotation(file, annotation, work) {
                    return Some(Value::Symbol(class));
                }
                self.python_annotation(file, annotation, work)?
            }
            StaticBindingKind::PythonInstance { constructor } => {
                let callable = self.python_constructor(file, constructor, work);
                return self.python_called_value(file, constructor, callable, work);
            }
            StaticBindingKind::PythonAlias { value } => {
                return self.python_name_value(file, value, work);
            }
            StaticBindingKind::PythonElement { iterable, position } => {
                self.python_element(file, iterable, position, work)?
            }
            StaticBindingKind::PythonUnpacked { value, position } => {
                self.python_unpacked(file, value, position, work)?
            }
            _ => return None,
        };
        Some(Value::Instance(class))
    }

    /// The class object a value holds through unchanged aliases.
    ///
    /// A value that another value constructs, iterates, or unpacks holds an instance, so the
    /// values that construct each other need no lookup in turn.
    fn python_held_class(
        &self,
        mut target: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut visited = BTreeSet::new();
        loop {
            if target.symbol.kinds.contains(&SymbolKind::Constructible) {
                return Some(target);
            }
            if !visited.insert(key(target)) {
                return None;
            }
            let file = self.files.declaring(target)?;
            if let Some(class) = self.python_alias_class(target) {
                return work.python_lookup(|_| Some(class));
            }
            let value = match *file.python_values.get(&target.symbol.name_range?.end)? {
                StaticBindingKind::PythonAnnotation { annotation } => {
                    return self.python_class_object_annotation(file, annotation, work);
                }
                StaticBindingKind::PythonAlias { value } => {
                    self.python_name_value(file, value, work)?
                }
                _ => return None,
            };
            target = match value {
                Value::Symbol(target) => target,
                // The value a class calls for an attribute is an instance of that class.
                Value::Member { assigned, .. }
                    if !assigned.symbol.kinds.contains(&SymbolKind::Constructible) =>
                {
                    assigned
                }
                Value::NoClass
                | Value::Member { .. }
                | Value::Instance(_)
                | Value::Checked { .. }
                | Value::Module(_) => return None,
            };
        }
    }

    /// The class a `type[Class]` annotation names, when `type` is the builtin.
    fn python_class_object_annotation(
        &self,
        file: &File<'source>,
        annotation: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let written = file.text(annotation)?;
        let inner = written
            .trim()
            .strip_prefix(PythonBuiltin::Type.as_str())?
            .strip_prefix('[')?
            .strip_suffix(']')?
            .trim();
        if file.by_name.contains_key(PythonBuiltin::Type.as_str())
            || file.blocked(annotation.start)
            || !matches!(
                self.python_star(file, PythonBuiltin::Type.as_str(), annotation.start, work),
                StarName::None
            )
        {
            return None;
        }
        let offset = inner.as_ptr() as usize - written.as_ptr() as usize;
        let start = annotation.start + u64::try_from(offset).ok()?;
        let range = ByteRange {
            start,
            end: start + u64::try_from(inner.len()).ok()?,
        };
        self.python_annotation(file, range, work)
    }

    fn python_property_result(
        &self,
        getter: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (file, annotation) = self.python_property_annotation(getter, work)?;
        self.python_annotation(file, annotation, work)
    }

    /// The return annotation of a property whose class body holds no other definition of the
    /// name than its setter and deleter.
    pub(super) fn python_property_annotation(
        &self,
        getter: Target<'source>,
        work: &mut Work,
    ) -> Option<(&File<'source>, ByteRange)> {
        let file = self.files.declaring(getter)?;
        let range = getter.symbol.name_range?;
        let StaticBindingKind::PythonFunction {
            annotation,
            decorator: Some(decorator),
            result: PythonResult::Value | PythonResult::Unknown,
        } = *file.python_values.get(&range.end)?
        else {
            return None;
        };
        if !PythonName::Property.matches(file.text(decorator)?)
            || file.blocked(decorator.start)
            || !matches!(
                self.python_star(file, PythonName::Property.as_str(), decorator.start, work),
                StarName::None
            )
        {
            return None;
        }
        for binding in file
            .by_name
            .get(PythonName::Property.as_str())
            .into_iter()
            .flatten()
        {
            if binding.scope.contains(decorator.start) {
                return None;
            }
        }
        let class = file.qualified_target(getter.symbol.container.as_deref()?)?;
        for binding in python_slot_bindings(file, class, &getter.symbol.name) {
            work.charge();
            if binding.name != range && !python_property_accessor(file, getter, binding) {
                return None;
            }
        }
        Some((file, annotation))
    }

    /// The class of what `callable` gives when the expression at `site` calls it.
    pub(super) fn python_call_value(
        &self,
        caller: &File<'source>,
        site: ByteRange,
        callable: Target<'source>,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        if callable.symbol.kinds.contains(&SymbolKind::Constructible) {
            return Some(Value::Instance(callable));
        }
        if !callable.symbol.kinds.contains(&SymbolKind::Callable) {
            // A value that holds a class object constructs an instance of that class.
            return self.python_held_class(callable, work).map(Value::Instance);
        }
        let file = self.files.declaring(callable)?;
        match file.python_values.get(&callable.symbol.name_range?.end) {
            Some(StaticBindingKind::PythonFunction {
                annotation,
                result: PythonResult::Value | PythonResult::Unknown,
                ..
            }) => {
                let text = file.text(*annotation)?.trim();
                if PythonKeyword::None.matches(text)
                    || (states_builtin(text)
                        && self.python_is_builtin(file, text, annotation.start, work))
                {
                    return Some(Value::NoClass);
                }
                let class = self.python_annotation(file, *annotation, work).or_else(|| {
                    let argument = self.python_type_argument(caller, site, callable, work)?;
                    self.python_type_class(&argument, work)
                });
                if let Some(class) = class {
                    return Some(Value::Instance(class));
                }
                let imported = self.python_library_name(file, *annotation, work)?;
                let (module, name) = imported.rsplit_once('.')?;
                (PythonModule::Builtins.matches(module) && states_builtin(name))
                    .then_some(Value::NoClass)
            }
            Some(_) => Some(Value::NoClass),
            None => self.python_returned_value(caller, site, callable, work),
        }
    }

    /// Ok(None) alone permits lookup to proceed to another class.
    fn python_own_slot(
        &self,
        class: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> Result<Option<Target<'source>>, ()> {
        let file = self.files.declaring(class).ok_or(())?;
        if file.python_class_unread(class.symbol) {
            return Err(());
        }
        if let Some(deletions) = file.python_deletions.get(&(name, class.symbol.item_range))
            && let Some(last) = deletions.iter().max_by_key(|row| row.name.start)
            && !python_slot_bindings(file, class, name)
                .any(|binding| binding.name.start > last.name.end)
        {
            return if Some(last.block) == class.symbol.body_range {
                Ok(None)
            } else {
                Err(())
            };
        }
        if let Some(target) = self.python_own_member(class, name, work) {
            // A plain function outside the direct class suite can be skipped.
            if matches!(
                target.symbol.python_overload.as_deref(),
                Some(rift_syntax::PythonOverload::Unknown)
            ) && target.symbol.range.start == target.symbol.item_range.start
            {
                return Err(());
            }
            return Ok(Some(target));
        }
        if python_slot_bindings(file, class, name).next().is_some() {
            return Err(());
        }
        Ok(None)
    }

    pub(super) fn python_own_member(
        &self,
        class: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let file = self.files.declaring(class)?;
        if file.python_class_unread(class.symbol) {
            return None;
        }
        let target = file.qualified_target(&format!("{}.{name}", class.symbol.qualified_name))?;
        let bindings = python_slot_bindings(file, class, name);
        if !target.symbol.kinds.contains(&SymbolKind::Callable) {
            // An instance write through `self` before the property goes through its setter;
            // the class body declares only the property, so the slot is the property.
            return Some(python_property_slot(file, target, bindings, work).unwrap_or(target));
        }
        file.by_name.get(name)?;
        // Getter, setter and deleter contributions of one property are one member slot.
        let mut property = true;
        let mut ordinary = true;
        for binding in bindings.clone() {
            work.charge();
            let contribution = file.target_at(binding.name);
            ordinary &= contribution.is_some_and(|method| {
                matches!(
                    method.symbol.python_overload.as_deref(),
                    Some(rift_syntax::PythonOverload::Ordinary)
                )
            });
            property &= contribution.is_some_and(|contribution| {
                contribution.symbol.kinds.contains(&SymbolKind::Property)
                    && contribution.symbol.qualified_name == target.symbol.qualified_name
            });
        }
        if property {
            return Some(target);
        }
        let binding = self
            .python_binding_group(file, bindings.clone(), work)
            .or_else(|| {
                // Only plain redefinitions use the last method. An overload group
                // whose decorator could not be verified remains unresolved.
                if !ordinary {
                    return None;
                }
                let last = bindings.max_by_key(|binding| binding.name.start)?;
                let method = file.target_at(last.name)?;
                (method.symbol.qualified_name == target.symbol.qualified_name).then_some(last)
            })?;
        file.target_at(binding.name)
    }

    pub(super) fn python_base_member(
        &self,
        class: Target<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if !self.python.names_member(name) {
            return None;
        }
        let order = self.python_class_order(class, work)?;
        for ancestor in order.classes().skip(1) {
            work.charge();
            if ancestor.blocks_member(name) {
                return None;
            }
            let ClassKey::Declaration(path, qualified) = ancestor else {
                continue;
            };
            if !self.python.declares(path, qualified, name)
                && !self.python.declares(path, qualified, "*")
            {
                continue;
            }
            let base = self.files.names(path)?.qualified_target(qualified)?;
            if let Some(target) = self.python_own_slot(base, name, work).ok()? {
                return Some(target);
            }
        }
        None
    }
}

/// The bindings of a class body that give `name` a value. An annotation without a value
/// declares a type alone.
fn python_slot_bindings<'index, 'source>(
    file: &'index File<'source>,
    class: Target<'source>,
    name: &str,
) -> impl Iterator<Item = &'source StaticBinding> + Clone + use<'index, 'source> {
    file.bindings_around(name, class.symbol.item_range)
        .filter(move |binding| {
            binding.scope == class.symbol.item_range
                && !file.python_module_binding(binding)
                && !matches!(binding.kind, StaticBindingKind::PythonMemberWrite { .. })
                && match binding.kind {
                    StaticBindingKind::PythonAnnotation { annotation } => {
                        usize::try_from(annotation.end)
                            .ok()
                            .and_then(|end| file.document.source.get(end..))
                            .is_some_and(|rest| {
                                rest.trim_start_matches([' ', '\t', '\\', '\r', '\n'])
                                    .starts_with('=')
                            })
                    }
                    _ => true,
                }
        })
}

/// Whether `binding` is the setter or deleter that `getter` decorates.
fn python_property_accessor(file: &File<'_>, getter: Target<'_>, binding: &StaticBinding) -> bool {
    let Some(contribution) = file.target_at(binding.name) else {
        return false;
    };
    let Some(decorators) = file.text(ByteRange {
        start: contribution.symbol.range.start,
        end: binding.name.start,
    }) else {
        return false;
    };
    let name = getter.symbol.name.as_str();
    contribution.symbol.kinds.contains(&SymbolKind::Property)
        && contribution.symbol.qualified_name == getter.symbol.qualified_name
        && [PythonName::Setter.as_str(), PythonName::Deleter.as_str()]
            .iter()
            .any(|accessor| {
                decorators
                    .strip_prefix('@')
                    .and_then(|rest| rest.strip_prefix(name))
                    .and_then(|rest| rest.strip_prefix('.'))
                    .and_then(|rest| rest.strip_prefix(accessor))
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            })
}

/// The first property contribution of `target` when every binding the class body holds for the
/// name is a contribution of that property.
fn python_property_slot<'source>(
    file: &File<'source>,
    target: Target<'source>,
    bindings: impl Iterator<Item = &'source StaticBinding>,
    work: &mut Work,
) -> Option<Target<'source>> {
    let mut first = None;
    for binding in bindings {
        work.charge();
        let contribution = file.target_at(binding.name)?;
        if !contribution.symbol.kinds.contains(&SymbolKind::Property)
            || contribution.symbol.qualified_name != target.symbol.qualified_name
        {
            return None;
        }
        first.get_or_insert(contribution);
    }
    first
}

type Bases<'source> = BTreeMap<ClassKey<'source>, Vec<Option<ClassKey<'source>>>>;
/// Bound the class linearizations used by one lookup, including cache hits.
const ORDER_STEPS_MAX: usize = 1 << 18;

fn order_steps(work: &mut Work, steps: usize) -> Option<()> {
    work.scratch.ready()?;
    let reads = &mut work.python_reads;
    let remaining = ORDER_STEPS_MAX.saturating_sub(reads.order_steps);
    let charged = steps.min(remaining);
    work.used = work.used.saturating_add(charged);
    reads.order_steps += charged;
    if steps >= remaining {
        reads.refusals.cuts += 1;
        return None;
    }
    Some(())
}

/// Orders every class after its bases, each class and base read once. A class whose bases
/// never get an order has a partial one.
fn order_classes<'source>(
    mut pending: Bases<'source>,
    orders: &mut Orders<'source>,
    work: &mut Work,
) -> Option<()> {
    let mut waiting = HashMap::<ClassKey<'source>, usize>::new();
    let mut derived = HashMap::<ClassKey<'source>, Vec<ClassKey<'source>>>::new();
    let mut ready = VecDeque::new();
    for (class, bases) in &pending {
        order_steps(work, bases.len())?;
        let known = bases.iter().flatten().collect::<BTreeSet<_>>();
        let mut missing = 0;
        for base in known {
            order_steps(work, 1)?;
            if let ClassKey::External(..) = base {
                orders.insert(*base, ClassOrder::inherited(ClassKey::Object, true));
            } else if !orders.contains_key(base) {
                missing += 1;
                derived.entry(*base).or_default().push(*class);
            }
        }
        if missing == 0 {
            ready.push_back(*class);
        } else {
            waiting.insert(*class, missing);
        }
    }
    // A linear chain moves this set to its next link. A second child of a
    // fork can reconstruct it from the shared order, without copying it here.
    let mut members = HashMap::new();
    while let Some(class) = ready.pop_front() {
        let Some(bases) = pending.remove(&class) else {
            continue;
        };
        let order = merge_order(class, &bases, orders, &mut members, work);

        if work.python_reads.order_steps >= ORDER_STEPS_MAX {
            return None;
        }
        orders.insert(class, order.unwrap_or_else(ClassOrder::invalid));
        for derived in derived.remove(&class).into_iter().flatten() {
            order_steps(work, 1)?;
            if let Some(missing) = waiting.get_mut(&derived) {
                *missing -= 1;
                if *missing == 0 {
                    ready.push_back(derived);
                }
            }
        }
    }
    for class in pending.into_keys() {
        order_steps(work, 1)?;
        orders.insert(class, ClassOrder::partial(class));
    }
    Some(())
}

fn merge_order<'source>(
    class: ClassKey<'source>,
    bases: &[Option<ClassKey<'source>>],
    orders: &Orders<'source>,
    members: &mut HashMap<ClassKey<'source>, HashSet<ClassKey<'source>>>,
    work: &mut Work,
) -> Option<ClassOrder<'source>> {
    order_steps(work, 1)?;
    if bases.is_empty() {
        return Some(ClassOrder::inherited(ClassKey::Object, true));
    }
    if let [base] = bases {
        let Some(base) = base else {
            return Some(ClassOrder::partial(class));
        };
        let order = orders.get(base)?;
        if let Some(mut set) = members.remove(base) {
            set.insert(class);
            members.insert(class, set);
        }
        return Some(match order.classes {
            OrderedClasses::Invalid => ClassOrder::invalid(),
            _ => ClassOrder::inherited(*base, order.complete),
        });
    }
    let mut known = BTreeSet::new();
    let mut complete = true;
    for base in bases {
        order_steps(work, 1)?;
        match base {
            Some(base) => {
                if !known.insert(*base) {
                    return None;
                }
                let order = orders.get(base)?;
                if matches!(order.classes, OrderedClasses::Invalid) {
                    return Some(ClassOrder::invalid());
                }
                complete &= order.complete;
            }
            None => complete = false,
        }
    }
    if !complete {
        // The first direct base precedes its own bases in every valid class order.
        // Unknown ancestors of another base can change the order after that point.
        let first = bases.first().copied().flatten();
        let classes = std::iter::once(class).chain(first).collect();
        return Some(ClassOrder::merged(classes, false));
    }
    merge_complete_order(class, bases, orders, members, work)
}

fn merge_complete_order<'source>(
    class: ClassKey<'source>,
    bases: &[Option<ClassKey<'source>>],
    orders: &Orders<'source>,
    members: &mut HashMap<ClassKey<'source>, HashSet<ClassKey<'source>>>,
    work: &mut Work,
) -> Option<ClassOrder<'source>> {
    if let [Some(left), Some(right)] = bases {
        // A repeated right base adds no constraint when it already
        // belongs to the left order, even if it has bases of its own.
        if members.get(left).is_some_and(|set| set.contains(right)) {
            let mut set = members.remove(left)?;
            set.insert(class);
            members.insert(class, set);
            return Some(ClassOrder::inherited(*left, true));
        }
        for (base, mixin, first) in [(*left, *right, false), (*right, *left, true)] {
            let OrderedClasses::Inherited(tail) = orders.get(&mixin)?.classes else {
                continue;
            };
            if base == ClassKey::Object {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(slot) = members.entry(base) {
                let order_of = |path, name| orders.get(&ClassKey::Declaration(path, name));
                let mut set = HashSet::new();
                for item in ordered(order_of, base) {
                    order_steps(work, 1)?;
                    set.insert(item);
                }
                slot.insert(set);
            }
            let set = members.get(&base)?;
            if !set.contains(&tail) {
                continue;
            }
            // C3 can take all of the left order until the shared tail.
            // A left mixin must instead precede the entire right order.
            let classes = if set.contains(&mixin) {
                if first {
                    return None;
                }
                OrderedClasses::Inherited(base)
            } else {
                if !first && tail == base {
                    return None;
                }
                OrderedClasses::Mixin {
                    base,
                    mixin,
                    before: if first { base } else { tail },
                }
            };
            let mut set = members.remove(&base)?;
            set.insert(mixin);
            set.insert(class);
            members.insert(class, set);
            return Some(ClassOrder {
                classes,
                complete: true,
            });
        }
    }
    let direct = bases.iter().copied().collect::<Option<Vec<_>>>()?;
    let mut sequences = Vec::with_capacity(direct.len() + 1);
    for base in &direct {
        let mut sequence = VecDeque::new();
        let order_of = |path, name| orders.get(&ClassKey::Declaration(path, name));
        for class in ordered(order_of, *base) {
            order_steps(work, 1)?;
            sequence.push_back(class);
        }
        sequences.push(sequence);
    }
    sequences.push(direct.into());
    let order = merge_sequences(class, sequences, work)?;
    if let OrderedClasses::Merged(classes) = &order.classes {
        order_steps(work, classes.len())?;
        members.insert(class, classes.iter().copied().collect());
    }
    Some(order)
}

/// Merges the orders of the bases of `class`, with its bases as the last sequence, by the C3
/// rule: the next class is the first head that no sequence holds behind its own head.
///
/// Each class leaves each sequence once, and the next head is read from an index, so the work
/// is the length of the sequences and does not grow with their number.
fn merge_sequences<'source>(
    class: ClassKey<'source>,
    sequences: Vec<VecDeque<ClassKey<'source>>>,
    work: &mut Work,
) -> Option<ClassOrder<'source>> {
    for sequence in &sequences {
        order_steps(work, sequence.len())?;
    }
    let mut merge = Merge::new(sequences);
    let mut order = vec![class];
    while !merge.heads.is_empty() {
        order.push(merge.take_next(work)?);
    }
    Some(ClassOrder::merged(order, true))
}

/// Sequences under a C3 merge, with their heads indexed.
struct Merge<'source> {
    sequences: Vec<VecDeque<ClassKey<'source>>>,
    /// How many sequences hold a class behind their head, for the classes one holds.
    behind: BTreeMap<ClassKey<'source>, usize>,
    /// The sequences each class heads.
    heads: BTreeMap<ClassKey<'source>, Vec<usize>>,
    /// The sequences whose head no sequence holds behind its own.
    ready: BTreeSet<usize>,
}

impl<'source> Merge<'source> {
    fn new(sequences: Vec<VecDeque<ClassKey<'source>>>) -> Self {
        let mut behind = BTreeMap::<_, usize>::new();
        let mut heads = BTreeMap::<_, Vec<_>>::new();
        for (index, sequence) in sequences.iter().enumerate() {
            for class in sequence.iter().skip(1) {
                *behind.entry(*class).or_default() += 1;
            }
            if let Some(head) = sequence.front() {
                heads.entry(*head).or_default().push(index);
            }
        }
        let ready = heads
            .iter()
            .filter(|(head, _)| !behind.contains_key(*head))
            .flat_map(|(_, sequences)| sequences.iter().copied())
            .collect();
        Self {
            sequences,
            behind,
            heads,
            ready,
        }
    }

    /// The next class of the merged order, removed from every sequence it heads. `None` where
    /// no order satisfies every sequence.
    fn take_next(&mut self, work: &mut Work) -> Option<ClassKey<'source>> {
        let first = *self.ready.first()?;
        let selected = *self.sequences.get(first)?.front()?;
        for index in self.heads.remove(&selected)? {
            order_steps(work, 1)?;
            self.ready.remove(&index);
            let sequence = self.sequences.get_mut(index)?;
            sequence.pop_front();
            let Some(&head) = sequence.front() else {
                continue;
            };
            let sequences = self.heads.entry(head).or_default();
            sequences.push(index);
            // The sequences a class already heads become ready when the last one behind ends.
            match self.behind.get_mut(&head) {
                Some(count) if *count > 1 => *count -= 1,
                Some(_) => {
                    self.behind.remove(&head);
                    self.ready.extend(sequences.iter().copied());
                }
                None => {
                    self.ready.insert(index);
                }
            }
        }
        Some(selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_builtin_classes_are_sorted() {
        assert!(BUILTIN_CLASSES.windows(2).all(|pair| pair[0] < pair[1]));
    }

    const NAMES: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];

    fn class(index: usize) -> ClassKey<'static> {
        ClassKey::Declaration(NAMES[index], "C")
    }

    /// The C3 rule as Python states it: scan every sequence for a head in no tail.
    fn scanned(
        class: ClassKey<'static>,
        mut sequences: Vec<VecDeque<ClassKey<'static>>>,
    ) -> Option<Vec<ClassKey<'static>>> {
        let mut order = vec![class];
        loop {
            sequences.retain(|sequence| !sequence.is_empty());
            if sequences.is_empty() {
                return Some(order);
            }
            let head = sequences.iter().map(|sequence| sequence[0]).find(|head| {
                !sequences
                    .iter()
                    .any(|sequence| sequence.iter().skip(1).any(|class| class == head))
            })?;
            order.push(head);
            for sequence in &mut sequences {
                if sequence[0] == head {
                    sequence.pop_front();
                }
            }
        }
    }

    #[test]
    fn mixin_links_share_their_orders_and_charge_linear_work() {
        let names = (0..4096).map(|i| i.to_string()).collect::<Vec<_>>();
        let link = |index: usize| ClassKey::Declaration(&names[index], "Link");
        let mixin = |index: usize| ClassKey::Declaration(&names[index], "Mixin");
        for (first, shared) in [(false, false), (true, false), (false, true)] {
            let mut pending = Bases::from([(link(0), vec![])]);
            for i in 1..names.len() {
                let leaf = mixin(if shared { 0 } else { i });
                pending.insert(leaf, vec![]);
                let mut bases = vec![Some(link(i - 1)), Some(leaf)];
                if first {
                    bases.reverse();
                }
                pending.insert(link(i), bases);
            }
            let mut work = Work::new();
            let mut orders = Orders::new();
            order_classes(pending, &mut orders, &mut work).expect("within budget");
            assert!(work.used < 16 * names.len(), "{}", work.used);
            let actual = ordered(
                |path, name| orders.get(&ClassKey::Declaration(path, name)),
                link(names.len() - 1),
            )
            .collect::<Vec<_>>();
            let mut expected = Vec::new();
            for i in (0..names.len()).rev() {
                expected.push(link(i));
                if first && i > 0 {
                    expected.push(mixin(i));
                }
            }
            if shared {
                expected.push(mixin(0));
            } else if !first {
                expected.extend((1..names.len()).map(mixin));
            }
            expected.push(ClassKey::Object);
            assert!(actual == expected);
        }
    }

    #[test]
    fn common_root_mixins_and_order_exhaustion() {
        let names = (0..2048).map(|i| i.to_string()).collect::<Vec<_>>();
        let link = |i: usize| ClassKey::Declaration(&names[i], "Link");
        let root = ClassKey::Declaration("root", "Root");
        for shared in [true, false] {
            let mut pending = Bases::from([(root, vec![]), (link(0), vec![Some(root)])]);
            for (i, name) in names.iter().enumerate().skip(1) {
                let mixin = ClassKey::Declaration(if shared { "same" } else { name }, "M");
                pending.insert(mixin, vec![Some(root)]);
                pending.insert(link(i), vec![Some(link(i - 1)), Some(mixin)]);
            }
            let mut work = Work::new();
            work.python_reads.order_steps = super::ORDER_STEPS_MAX - 8;
            assert!(order_classes(pending.clone(), &mut Orders::new(), &mut work).is_none());
            assert_eq!(work.python_reads.refusals.cuts, 1);
            let mut work = Work::new();
            let mut orders = Orders::new();
            order_classes(pending, &mut orders, &mut work).expect("linear");
            assert!(work.used < 16 * names.len());
            let actual = ordered(
                |path, name| orders.get(&ClassKey::Declaration(path, name)),
                link(names.len() - 1),
            )
            .collect::<Vec<_>>();
            assert_eq!(
                actual.len(),
                names.len() + 2 + if shared { 1 } else { names.len() - 1 }
            );
            assert!(actual[actual.len() - 2] == root);
            assert!(
                actual[names.len()]
                    == ClassKey::Declaration(if shared { "same" } else { "1" }, "M")
            );
        }
    }

    #[test]
    fn merged_orders_equal_a_scan_over_generated_hierarchies() {
        let mut state = 1_u64;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            usize::try_from(state >> 33).expect("31 bits") % bound
        };
        let (mut merged, mut refused) = (0, 0);
        for _ in 0..2_000 {
            let mut orders: Vec<Option<Vec<ClassKey<'static>>>> = Vec::new();
            for index in 0..NAMES.len() {
                let mut bases = Vec::new();
                for _ in 0..next(4) {
                    let base = next(index.max(1));
                    if base < index && !bases.contains(&base) {
                        bases.push(base);
                    }
                }
                let sequences = bases
                    .iter()
                    .map(|base| orders[*base].clone().map(VecDeque::from))
                    .chain([Some(bases.iter().map(|base| class(*base)).collect())])
                    .collect::<Option<Vec<_>>>();
                let Some(sequences) = sequences else {
                    orders.push(None);
                    continue;
                };
                let expected = scanned(class(index), sequences.clone());
                let mut work = Work::new();
                let found = merge_sequences(class(index), sequences, &mut work).map(|order| {
                    let OrderedClasses::Merged(classes) = order.classes else {
                        panic!("a merged order");
                    };
                    classes
                });
                assert_eq!(found.is_some(), expected.is_some());
                assert!(found == expected, "class {index}");
                match expected {
                    Some(_) => merged += 1,
                    None => refused += 1,
                }
                orders.push(expected);
            }
        }
        assert!(merged > 1_000 && refused > 100, "{merged} {refused}");
    }
}
