//! Python names typed by the elements of the container they iterate or unpack.

use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, PythonBuiltin, PythonKeyword, PythonModule, PythonName, PythonPosition,
    PythonResult, PythonReturn, StaticBinding, StaticBindingKind, StaticCall, StaticCallee,
};

use super::super::replay::record_name;
use super::super::{File, Index, PythonAppends, Target, Work};
use super::annotations::{annotation_text, slice_range, top_level_parts};
use super::classes::TYPING_MODULES;
use super::lookups::{Asked, Receiver, Step};
use super::star_imports::StarName;
use super::{Lookup, Value, edge_python_binding, is_super};

/// Type arguments a container takes and what iterating it produces.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    /// One type argument, the element, which an index finds.
    Sequence,
    /// One type argument, the element, which only iteration finds.
    Iterable,
    /// The first type argument is the element.
    Generator,
    /// Key and value type arguments; iteration produces keys.
    Mapping,
    /// One type argument for each part, or one repeated by `...`.
    Tuple,
}

/// Containers of the `builtins` module.
const BUILTIN_CONTAINERS: [(PythonBuiltin, Container); 5] = [
    (PythonBuiltin::List, Container::Sequence),
    (PythonBuiltin::Set, Container::Iterable),
    (PythonBuiltin::Frozenset, Container::Iterable),
    (PythonBuiltin::Dict, Container::Mapping),
    (PythonBuiltin::Tuple, Container::Tuple),
];

/// A container's name in its module.
type NamedContainer = (PythonKeyword, Container);

/// Containers of `typing` and `typing_extensions`.
const TYPING_CONTAINERS: [NamedContainer; 18] = [
    (PythonKeyword::TypingList, Container::Sequence),
    (PythonKeyword::TypingSet, Container::Iterable),
    (PythonKeyword::FrozenSet, Container::Iterable),
    (PythonKeyword::Sequence, Container::Sequence),
    (PythonKeyword::MutableSequence, Container::Sequence),
    (PythonKeyword::Iterable, Container::Iterable),
    (PythonKeyword::Iterator, Container::Iterable),
    (PythonKeyword::Collection, Container::Iterable),
    (PythonKeyword::AbstractSet, Container::Iterable),
    (PythonKeyword::MutableSet, Container::Iterable),
    (PythonKeyword::TypingDeque, Container::Sequence),
    (PythonKeyword::Generator, Container::Generator),
    (PythonKeyword::TypingDict, Container::Mapping),
    (PythonKeyword::DefaultDict, Container::Mapping),
    (PythonKeyword::OrderedDict, Container::Mapping),
    (PythonKeyword::Mapping, Container::Mapping),
    (PythonKeyword::MutableMapping, Container::Mapping),
    (PythonKeyword::TypingTuple, Container::Tuple),
];

/// Containers of `collections.abc`.
const ABSTRACT_CONTAINERS: [NamedContainer; 10] = [
    (PythonKeyword::Sequence, Container::Sequence),
    (PythonKeyword::MutableSequence, Container::Sequence),
    (PythonKeyword::Iterable, Container::Iterable),
    (PythonKeyword::Iterator, Container::Iterable),
    (PythonKeyword::Collection, Container::Iterable),
    (PythonKeyword::TypingSet, Container::Iterable),
    (PythonKeyword::MutableSet, Container::Iterable),
    (PythonKeyword::Generator, Container::Generator),
    (PythonKeyword::Mapping, Container::Mapping),
    (PythonKeyword::MutableMapping, Container::Mapping),
];

/// Containers of `collections`.
const COLLECTIONS_CONTAINERS: [NamedContainer; 3] = [
    (PythonKeyword::Deque, Container::Sequence),
    (PythonKeyword::Defaultdict, Container::Mapping),
    (PythonKeyword::OrderedDict, Container::Mapping),
];

/// Containers of the standard library, by the modules that provide them.
const LIBRARY_CONTAINERS: [(&[PythonModule], &[NamedContainer]); 3] = [
    (&TYPING_MODULES, &TYPING_CONTAINERS),
    (&[PythonModule::CollectionsAbc], &ABSTRACT_CONTAINERS),
    (&[PythonModule::Collections], &COLLECTIONS_CONTAINERS),
];

/// A type that a source file states.
pub(super) enum Type<'index, 'source> {
    /// A type expression.
    Written(&'index File<'source>, ByteRange),
    /// A tuple of values with these types, as far as they are stated.
    Parts(Vec<Option<Self>>),
    /// Expressions whose values all have the type.
    Values(&'index File<'source>, Vec<ByteRange>),
    /// The same for an attribute, with what the method that assigns it is called on.
    Assigned(&'index File<'source>, Vec<ByteRange>, Option<Receiver>),
    /// A container whose elements have the type.
    Container(Box<Self>),
}

impl Type<'_, '_> {
    /// The type of an attribute that the method `called` assigns. A list with other uses than
    /// its own loops states no elements, so no attribute holds a container of values.
    fn called_on(self, called: Option<Receiver>) -> Self {
        match self {
            Self::Values(file, values) => Self::Assigned(file, values, called),
            stated => stated,
        }
    }
}

/// The type arguments of a container annotation.
struct Arguments {
    container: Container,
    members: Vec<ByteRange>,
    /// Whether the tuple annotation repeats its first argument.
    repeated: bool,
}

impl Arguments {
    /// The type argument that names each element, when one does.
    fn element(&self) -> Option<ByteRange> {
        match self.container {
            Container::Sequence
            | Container::Iterable
            | Container::Generator
            | Container::Mapping => self.members.first().copied(),
            Container::Tuple => self.repeated.then(|| self.members.first().copied())?,
        }
    }
}

impl<'source> Index<'source> {
    /// The class of each element a loop over `iterable` binds, or of one part of each element.
    pub(super) fn python_element(
        &self,
        file: &File<'source>,
        iterable: ByteRange,
        position: Option<PythonPosition>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let element = self.python_element_type(file, iterable, position, work)?;
        self.python_type_class(&element, work)
    }

    /// The class of one part of `value`.
    pub(super) fn python_unpacked(
        &self,
        file: &File<'source>,
        value: ByteRange,
        position: PythonPosition,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let unpacked = self.python_value_type(file, value, work)?;
        let part = self.python_part(unpacked, position, work)?;
        self.python_type_class(&part, work)
    }

    pub(super) fn python_type_class(
        &self,
        stated: &Type<'_, 'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        match stated {
            Type::Written(file, range) => self.python_annotation(file, *range, work),
            Type::Values(file, values) => self.python_values_class(file, values, work),
            Type::Assigned(file, values, called) => work
                .python_written_first(*called, |work| {
                    // Another assignment of the attribute can still give a class.
                    self.python_values_class(file, values, work)
                        .map_or(Lookup::Unknown, Lookup::Known)
                })
                .into_option(),
            Type::Parts(_) | Type::Container(_) => None,
        }
    }

    /// The one class every expression constructs or holds an instance of. The first expression
    /// stands for all of them where an element depends on its own list.
    fn python_values_class(
        &self,
        file: &File<'source>,
        values: &[ByteRange],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.python_values_lookup(file, values, work).into_option()
    }

    /// The same, and whether every value certainly holds no instance. Where they hold
    /// instances of different classes, nothing is known.
    fn python_values_lookup(
        &self,
        file: &File<'source>,
        values: &[ByteRange],
        work: &mut Work,
    ) -> Lookup<Target<'source>> {
        let Some(&first) = values.first() else {
            return Lookup::Unknown;
        };
        work.python_expression(file, first, |work, _, _| {
            let mut agreed: Option<Target<'source>> = None;
            let mut is_refused = false;
            for &value in values {
                let held = self.python_once(file, Asked::Class(value), work, |work| {
                    self.python_expression_value(file, value, work)
                });
                let class = match held {
                    None => return Some(Lookup::Unknown),
                    Some(Value::Instance(class) | Value::Checked { class, .. }) => class,
                    Some(_) => {
                        is_refused = true;
                        continue;
                    }
                };
                if agreed.is_some_and(|known| {
                    known.file.path != class.file.path
                        || known.symbol.qualified_name != class.symbol.qualified_name
                }) {
                    return Some(Lookup::Unknown);
                }
                agreed = Some(class);
            }
            Some(match agreed {
                Some(class) if !is_refused => Lookup::Known(class),
                None if is_refused => Lookup::NoClass,
                _ => Lookup::Unknown,
            })
        })
        .unwrap_or(Lookup::Unknown)
    }

    /// The class or instance that a call or a written name gives.
    pub(super) fn python_expression_value(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        if let Some(call) = call_at(file, value) {
            let callable = self.edge_python_call(file, call, work);
            return self.python_called_value(file, call.callee_range, callable, work);
        }
        let value = self.python_name_value(file, value, work)?;
        self.python_receiver(value, work)
    }

    /// The one class of what `function`, which has no return annotation, returns when the
    /// expression at `site` calls it.
    pub(super) fn python_returned_value(
        &self,
        caller: &File<'source>,
        site: ByteRange,
        function: Target<'source>,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        self.python_result_value(function, work, |work| {
            self.python_called_receiver(caller, site, function, work)
        })
    }

    /// The same for a call that `receiver` tells the receiver of.
    fn python_result_class(
        &self,
        function: Target<'source>,
        work: &mut Work,
        receiver: impl FnOnce(&mut Work) -> Option<Receiver>,
    ) -> Option<Target<'source>> {
        match self.python_result_value(function, work, receiver)? {
            Value::Instance(class) => Some(class),
            _ => None,
        }
    }

    fn python_result_value(
        &self,
        function: Target<'source>,
        work: &mut Work,
        receiver: impl FnOnce(&mut Work) -> Option<Receiver>,
    ) -> Option<Value<'source>> {
        if work.python_written {
            return None;
        }
        let result = PythonReturn::result_name(&function.symbol.qualified_name);
        record_name(function.file.path.as_str(), &result);
        let file = self.files.declaring(function)?;
        let name = function.symbol.name_range?;
        if file.facts.python_returns_of(name).is_empty() {
            return None;
        }
        let called = receiver(work);
        let around = std::mem::replace(&mut work.python_called, called);
        let returned = self.python_step(file, Step::Returned(name), work);
        work.python_called = around;
        returned
    }

    /// The class of what `with` gives the name behind its `as` for an instance of `class`.
    pub(super) fn python_entered_class(
        &self,
        class: Target<'source>,
        is_async: bool,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let name = if is_async {
            PythonName::AsyncEnter
        } else {
            PythonName::Enter
        };
        let method = self.python_member_value(Value::Instance(class), name.as_str(), work)?;
        let method = self
            .value_target(method)
            .filter(|method| method.symbol.kinds.contains(&SymbolKind::Callable))?;
        let file = self.files.declaring(method)?;
        match file.python_values.get(&method.symbol.name_range?.end) {
            Some(StaticBindingKind::PythonFunction {
                annotation, result, ..
            }) => {
                let is_entered = match result {
                    PythonResult::Value => !is_async,
                    PythonResult::Coroutine => is_async,
                    PythonResult::Unknown => true,
                };
                self.python_annotation(file, *annotation, work)
                    .filter(|_| is_entered)
            }
            Some(_) => None,
            // The values an `async` function returns are not captured.
            None if is_async => None,
            None => {
                let declaring = file.qualified_target(method.symbol.container.as_deref()?)?;
                self.python_result_class(method, work, |work| {
                    self.python_method_receiver(method, declaring, Some(class), work)
                })
            }
        }
    }

    /// The class of what a function under `contextlib.contextmanager` yields, when `call` calls
    /// one.
    pub(super) fn python_managed_class(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let callable = self.edge_python_call(file, call, work)?;
        let file = self.files.declaring(callable)?;
        let StaticBindingKind::PythonFunction {
            annotation,
            decorator: Some(decorator),
            result: PythonResult::Value,
        } = *file.python_values.get(&callable.symbol.name_range?.end)?
        else {
            return None;
        };
        let decorator = self.python_library_name(file, decorator, work)?;
        let (module, name) = decorator.rsplit_once('.')?;
        if !PythonModule::Contextlib.matches(module) || !PythonName::ContextManager.matches(name) {
            return None;
        }
        let arguments = self.python_arguments(file, annotation, work)?;
        let is_iterated = matches!(
            arguments.container,
            Container::Iterable | Container::Generator
        );
        self.python_annotation(file, arguments.element().filter(|_| is_iterated)?, work)
    }

    /// The one class of every value that the function named at `function` returns.
    pub(super) fn python_returned(
        &self,
        file: &File<'source>,
        function: ByteRange,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        let returns = file.facts.python_returns_of(function);
        if returns.iter().any(|returned| returned.value.is_none()) {
            return Some(Value::NoClass);
        }
        let values = returns
            .iter()
            .filter_map(|returned| returned.value)
            .collect::<Vec<_>>();
        match self.python_values_lookup(file, &values, work) {
            Lookup::Unknown => None,
            Lookup::NoClass => Some(Value::NoClass),
            Lookup::Known(class) => Some(Value::Instance(class)),
        }
    }

    /// What `function` is called on at `site`. A class below the one that declares it can
    /// have members in place of those the function reads.
    fn python_called_receiver(
        &self,
        caller: &File<'source>,
        site: ByteRange,
        function: Target<'source>,
        work: &mut Work,
    ) -> Option<Receiver> {
        let container = function.symbol.container.as_deref();
        let declaring = container
            .and_then(|name| self.files.declaring(function)?.qualified_target(name))
            .filter(|class| class.symbol.kinds.contains(&SymbolKind::Constructible));
        let Some(declaring) = declaring else {
            // A function inside a method reads the receiver of that method.
            return work
                .python_called
                .filter(|called| called.is_around(function));
        };
        let class = self.python_called_class(caller, site, work);
        self.python_method_receiver(function, declaring, class, work)
    }

    fn python_called_class(
        &self,
        caller: &File<'source>,
        site: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let StaticCallee::Member { receiver, .. } = call_of(caller, site)?.callee else {
            return None;
        };
        let value = if is_super(caller.text(receiver)?) {
            let method = caller.enclosing_callable(site)?;
            let receivers = caller.python_receivers.get(&method.symbol.item_range)?;
            self.declared_value(caller, receivers.first()?, work)?
        } else {
            self.python_step(caller, Step::Called(receiver), work)?
        };
        match value {
            Value::Instance(class) => Some(class),
            _ => None,
        }
    }

    fn python_element_type<'index>(
        &'index self,
        file: &'index File<'source>,
        iterable: ByteRange,
        position: Option<PythonPosition>,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let iterated = match self.python_value_type(file, iterable, work)? {
            Type::Written(file, annotation) => {
                let element = self.python_arguments(file, annotation, work)?.element()?;
                Type::Written(file, element)
            }
            Type::Container(element) => *element,
            Type::Parts(_) | Type::Values(..) | Type::Assigned(..) => return None,
        };
        match position {
            Some(position) => self.python_part(iterated, position, work),
            None => Some(iterated),
        }
    }

    /// The type of one part when a value of `unpacked` is unpacked into `position.count` parts.
    fn python_part<'index>(
        &self,
        unpacked: Type<'index, 'source>,
        position: PythonPosition,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let index = usize::try_from(position.index).ok()?;
        let count = usize::try_from(position.count).ok()?;
        match unpacked {
            Type::Container(element) => Some(*element),
            Type::Parts(parts) if count == parts.len() => parts.into_iter().nth(index)?,
            Type::Parts(_) => None,
            Type::Written(file, annotation) => {
                let arguments = self.python_arguments(file, annotation, work)?;
                let part = match arguments.element() {
                    Some(element) => element,
                    None if count == arguments.members.len() => *arguments.members.get(index)?,
                    None => return None,
                };
                Some(Type::Written(file, part))
            }
            Type::Values(file, values) => {
                let parts = tuple_parts(file, &values, (index, count), work)?;
                Some(Type::Values(file, parts))
            }
            Type::Assigned(file, values, called) => {
                let parts = tuple_parts(file, &values, (index, count), work)?;
                Some(Type::Assigned(file, parts, called))
            }
        }
    }

    /// The type stated for the value of an expression: by the annotation of the called
    /// function, of the name or of the member, by the container its name is an element of, or
    /// by the values appended to its empty list.
    pub(super) fn python_value_type<'index>(
        &'index self,
        file: &'index File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        work.python_expression(file, value, |work, value, next| {
            if let Some(call) = call_at(file, value) {
                return self.python_call_type(file, call, work);
            }
            if let Some(operation) = file.python_operation_at(value) {
                return self.python_operation_type(file, operation, work);
            }
            let text = file.text(value)?.trim();
            if text.contains('.') {
                let (declaration, class) = match self.python_name_value(file, value, work)? {
                    Value::Symbol(target) => (target, None),
                    Value::Member {
                        declaration, class, ..
                    } => (declaration, class),
                    Value::NoClass
                    | Value::Instance(_)
                    | Value::Checked { .. }
                    | Value::Module(_) => return None,
                };
                let called = self.python_attribute_receiver(declaration, class, work);
                let stated = work
                    .python_written_first(called, |work| {
                        let Some(stated) = self.python_declared_type(declaration, work) else {
                            return Lookup::Unknown;
                        };
                        let is_none = matches!(&stated, Type::Written(file, written)
                            if file.text(*written).is_some_and(|text|
                                PythonKeyword::None.matches(text.trim())));
                        if is_none && !self.python_assigned_none((declaration, class), work) {
                            return Lookup::Unknown;
                        }
                        Lookup::Known(stated)
                    })
                    .into_option()?;
                return Some(stated.called_on(called));
            }
            let binding = edge_python_binding(self, file, text, value.start, work)?;
            if let StaticBindingKind::PythonAlias { value } = binding.kind {
                *next = Some(value);
                return None;
            }
            if let StaticBindingKind::PythonEmptyList = binding.kind {
                return self.python_appended_type(file, binding, value.start, work);
            }
            if let StaticBindingKind::PythonImport { .. } = binding.kind {
                let declaration = self.value_target(self.binding_value(file, binding, work)?)?;
                return self.python_declared_type(declaration, work);
            }
            self.python_binding_type(file, binding.kind, work)
        })
    }

    fn python_call_type<'index>(
        &'index self,
        file: &'index File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let read = self.python_library_type(file, call, work);
        if read.is_some() {
            return read;
        }
        let callee = self.edge_python_call(file, call, work)?;
        self.python_returned_type(callee)
    }

    /// The type of what a call gives that no file declares the callable of.
    fn python_library_type<'index>(
        &'index self,
        file: &'index File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        self.python_mapping_read(file, call, work)
            .or_else(|| self.python_paired_type(file, call, work))
    }

    /// The iterable a call of the builtin `enumerate` or `zip` gives: of a number beside an
    /// element of the argument, or of one element of each argument.
    fn python_paired_type<'index>(
        &'index self,
        file: &'index File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let name = file.text(call.callee_range)?;
        let builtin = PythonBuiltin::parse(name)?;
        if !matches!(builtin, PythonBuiltin::Enumerate | PythonBuiltin::Zip)
            || !self.python_is_builtin(file, name, call.callee_range.start, work)
        {
            return None;
        }
        let arguments = call_arguments(file, call, work)?;
        // A starred argument stands for any number of them.
        let is_starred = |argument: &ByteRange| {
            file.text(*argument)
                .is_none_or(|text| text.starts_with(PythonKeyword::Star.as_str()))
        };
        if arguments.iter().any(is_starred) {
            return None;
        }
        let mut element = |argument| self.python_element_type(file, argument, None, work);
        let parts = if builtin == PythonBuiltin::Enumerate {
            vec![None, element(*arguments.first()?)]
        } else {
            arguments
                .into_iter()
                .filter(|argument| !is_strict_option(file, *argument))
                .map(element)
                .collect()
        };
        Some(Type::Container(Box::new(Type::Parts(parts))))
    }

    /// What the call that a name is assigned gets its value from. The name written at
    /// `constructor` tells it, also where a stub alone declares it or it holds a class; for a
    /// method of `super()` only the call does.
    pub(super) fn python_constructor(
        &self,
        file: &File<'source>,
        constructor: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let of_super = call_of(file, constructor).filter(|call| match call.callee {
            StaticCallee::Member { receiver, .. } => file.text(receiver).is_some_and(is_super),
            _ => false,
        });
        match of_super {
            Some(call) => self.edge_python_call(file, call, work),
            None => self.edge_python_name(file, constructor, work),
        }
    }

    /// The class of what a call of `callable` at `callee` gives. No file declares the methods
    /// of a mapping, so a call of one has no callable.
    pub(super) fn python_called_value(
        &self,
        file: &File<'source>,
        callee: ByteRange,
        callable: Option<Target<'source>>,
        work: &mut Work,
    ) -> Option<Value<'source>> {
        if let Some(callable) = callable {
            return self.python_call_value(file, callee, callable, work);
        }
        let read = self.python_mapping_read(file, call_of(file, callee)?, work)?;
        self.python_type_class(&read, work).map(Value::Instance)
    }

    /// The type of what `container[index]` gives. A number finds an element of a sequence, and
    /// a written one a part of a tuple.
    pub(super) fn python_indexed_type<'index>(
        &'index self,
        file: &'index File<'source>,
        container: ByteRange,
        (index, is_number): (ByteRange, bool),
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let Type::Written(source, annotation) = self.python_value_type(file, container, work)?
        else {
            return None;
        };
        let arguments = self.python_arguments(source, annotation, work)?;
        let is_number = is_number
            || (matches!(arguments.container, Container::Sequence | Container::Tuple)
                && self.python_integer(file, index, work));
        let element = match (arguments.container, arguments.element()) {
            (Container::Mapping, _) => *arguments.members.get(1)?,
            (Container::Sequence | Container::Tuple, Some(element)) if is_number => element,
            (Container::Tuple, None) if is_number => {
                // A starred member stands for any number of parts.
                let is_starred = |member: &ByteRange| {
                    let text = source.text(*member);
                    text.is_none_or(|text| text.starts_with(PythonKeyword::Star.as_str()))
                };
                if arguments.members.iter().any(is_starred) {
                    return None;
                }
                let index = file.text(index)?.parse::<usize>().ok()?;
                *arguments.members.get(index)?
            }
            _ => return None,
        };
        Some(Type::Written(source, element))
    }

    /// What a method of a declared mapping returns: the iterable of its keys, values or
    /// entries, or the value that `get` finds. A missing key gives `None`, which has no member.
    fn python_mapping_read<'index>(
        &'index self,
        file: &'index File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let StaticCallee::Member { receiver, member } = call.callee else {
            return None;
        };
        let read = PythonKeyword::parse(file.text(member)?)?;
        match read {
            PythonKeyword::Keys | PythonKeyword::Values | PythonKeyword::Items => {}
            // A second argument is another value the call can give.
            PythonKeyword::Get => {
                let key = file.text(single_argument(file, call, work)?)?;
                if key.starts_with(PythonKeyword::Star.as_str()) {
                    return None;
                }
            }
            _ => return None,
        }
        let Type::Written(source, annotation) = self.python_value_type(file, receiver, work)?
        else {
            return None;
        };
        let arguments = self.python_arguments(source, annotation, work)?;
        if arguments.container != Container::Mapping {
            return None;
        }
        let &[key, value] = arguments.members.as_slice() else {
            return None;
        };
        let element = match read {
            PythonKeyword::Get => return Some(Type::Written(source, value)),
            PythonKeyword::Keys => Type::Written(source, key),
            PythonKeyword::Values => Type::Written(source, value),
            _ => Type::Parts(
                [key, value]
                    .map(|part| Some(Type::Written(source, part)))
                    .into(),
            ),
        };
        Some(Type::Container(Box::new(element)))
    }

    /// The return type a function declares.
    fn python_returned_type(&self, callable: Target<'source>) -> Option<Type<'_, 'source>> {
        let file = self.files.declaring(callable)?;
        match *file.python_values.get(&callable.symbol.name_range?.end)? {
            StaticBindingKind::PythonFunction {
                annotation,
                result: PythonResult::Value | PythonResult::Unknown,
                ..
            } => Some(Type::Written(file, annotation)),
            _ => None,
        }
    }

    /// The type stated for the value a declaration holds.
    fn python_declared_type(
        &self,
        declaration: Target<'source>,
        work: &mut Work,
    ) -> Option<Type<'_, 'source>> {
        if declaration.symbol.kinds.contains(&SymbolKind::Property) {
            let (file, annotation) = self.python_property_annotation(declaration, work)?;
            return Some(Type::Written(file, annotation));
        }
        let file = self.files.declaring(declaration)?;
        let kind = *file
            .python_values
            .get(&declaration.symbol.name_range?.end)?;
        self.python_binding_type(file, kind, work)
    }

    fn python_binding_type<'index>(
        &'index self,
        file: &'index File<'source>,
        kind: StaticBindingKind,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        match kind {
            StaticBindingKind::PythonAnnotation { annotation } => {
                Some(Type::Written(file, annotation))
            }
            StaticBindingKind::PythonAlias { value } => self.python_value_type(file, value, work),
            StaticBindingKind::PythonInstance { constructor } => {
                match self.python_constructor(file, constructor, work) {
                    Some(callable) => self.python_returned_type(callable),
                    None => self.python_library_type(file, call_of(file, constructor)?, work),
                }
            }
            StaticBindingKind::PythonElement { iterable, position } => {
                self.python_element_type(file, iterable, position, work)
            }
            StaticBindingKind::PythonUnpacked { value, position } => {
                let unpacked = self.python_value_type(file, value, work)?;
                self.python_part(unpacked, position, work)
            }
            _ => None,
        }
    }

    /// A list that one name of a callable holds from an empty literal, typed by the values
    /// appended to it before `position`, or anywhere in a loop around both.
    ///
    /// The captured binding states that every other use of the name leaves its elements as
    /// they were.
    fn python_appended_type<'index>(
        &'index self,
        file: &'index File<'source>,
        list: &'source StaticBinding,
        position: u64,
        work: &mut Work,
    ) -> Option<Type<'index, 'source>> {
        let owner = file.enclosing_callable(list.name)?;
        let reader = file.enclosing_callable(ByteRange {
            start: position,
            end: position.checked_add(1)?,
        })?;
        if owner.symbol.item_range != list.scope || reader.symbol.item_range != list.scope {
            return None;
        }
        let mut values = Vec::new();
        for (call, value) in self.python_appends(file, list, work)? {
            let repeated = || {
                file.facts
                    .loops()
                    .iter()
                    .any(|range| range.contains(position) && range.contains(call.start))
            };
            work.charge();
            if call.start < position || repeated() {
                values.push(value);
            }
        }
        (!values.is_empty()).then(|| Type::Container(Box::new(Type::Values(file, values))))
    }

    /// The `append` calls on a list and the appended expressions, read once for each list.
    fn python_appends(
        &self,
        file: &File<'source>,
        list: &'source StaticBinding,
        work: &mut Work,
    ) -> Option<PythonAppends> {
        let key = (file.document.path.as_str().as_ptr() as usize, list.name);
        if let Some(known) = work.python_appends.get(&key) {
            return known.clone();
        }
        let attempt = crate::resolution_budget::Lookup::start();
        let found = self.python_append_calls(file, list, work);
        // A read that waits for a name has found nothing yet.
        if !work.python_reads.waits() && !attempt.refused() {
            work.python_appends.insert(key, found.clone());
        }
        found
    }

    fn python_append_calls(
        &self,
        file: &File<'source>,
        list: &'source StaticBinding,
        work: &mut Work,
    ) -> Option<PythonAppends> {
        let name = file.text(list.name)?;
        let mut appends = Vec::new();
        for call in file
            .python_calls
            .range(list.scope.start..list.scope.end)
            .flat_map(|(_, calls)| calls)
        {
            work.charge();
            let StaticCallee::Member { receiver, member } = call.callee else {
                continue;
            };
            if file.text(receiver) != Some(name)
                || file
                    .text(member)
                    .is_none_or(|text| !PythonKeyword::Append.matches(text))
            {
                continue;
            }
            let held = edge_python_binding(self, file, name, receiver.start, work)?;
            if held != list || file.enclosing_callable(call.range)?.symbol.item_range != list.scope
            {
                return None;
            }
            appends.push((call.range, single_argument(file, call, work)?));
        }
        Some(appends)
    }

    /// The type arguments of a container annotation, also inside `Optional[...]` and beside
    /// `None`.
    fn python_arguments(
        &self,
        file: &File<'source>,
        annotation: ByteRange,
        work: &mut Work,
    ) -> Option<Arguments> {
        work.python_lookup(|work| {
            let annotation = self.python_stated_annotation(file, annotation, work)?;
            let written = file.text(annotation)?;
            let text = annotation_text(written);
            let mut alternatives = top_level_parts(text, '|', work)
                .into_iter()
                .filter(|part| !PythonKeyword::None.matches(part));
            let (Some(text), None) = (alternatives.next(), alternatives.next()) else {
                return None;
            };
            let (head, inner) = text.strip_suffix(']')?.split_once('[')?;
            let container =
                self.python_container(file, slice_range(annotation, written, head.trim())?, work)?;
            let members = top_level_parts(inner, ',', work);
            let repeated =
                container == Container::Tuple && matches!(members.as_slice(), [_, repeated] if PythonKeyword::Ellipsis.matches(repeated));
            let expected = match container {
                Container::Sequence | Container::Iterable => members.len() == 1,
                Container::Mapping => members.len() == 2,
                Container::Generator | Container::Tuple => !members.is_empty(),
            };
            if !expected {
                return None;
            }
            Some(Arguments {
                container,
                members: members
                    .into_iter()
                    .map(|member| slice_range(annotation, written, member))
                    .collect::<Option<_>>()?,
                repeated,
            })
        })
    }

    fn python_container(
        &self,
        file: &File<'source>,
        head: ByteRange,
        work: &mut Work,
    ) -> Option<Container> {
        let text = file.text(head)?;
        if let Some((_, container)) = BUILTIN_CONTAINERS
            .iter()
            .find(|(name, _)| name.matches(text))
        {
            return self
                .python_is_builtin(file, text, head.start, work)
                .then_some(*container);
        }
        let qualified = self.python_library_name(file, head, work)?;
        let (module, name) = qualified.rsplit_once('.')?;
        let module = PythonModule::parse(module)?;
        let name = PythonKeyword::parse(name)?;
        LIBRARY_CONTAINERS
            .iter()
            .filter(|(modules, _)| modules.contains(&module))
            .flat_map(|(_, containers)| containers.iter())
            .find(|(container, _)| *container == name)
            .map(|(_, container)| *container)
    }

    /// Whether the builtin `name` is what its name reads at `position`.
    pub(super) fn python_is_builtin(
        &self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> bool {
        !file.by_name.contains_key(name)
            && !file.blocked(position)
            && matches!(self.python_star(file, name, position, work), StarName::None)
    }
}

/// The part at `index` of every value, when each one is written as a tuple of `count` parts.
fn tuple_parts(
    file: &File<'_>,
    values: &[ByteRange],
    (index, count): (usize, usize),
    work: &mut Work,
) -> Option<Vec<ByteRange>> {
    let mut parts = Vec::with_capacity(values.len());
    for &value in values {
        work.charge();
        let written = file.text(value)?;
        let tuple = written.strip_prefix('(')?.strip_suffix(')')?;
        let members = top_level_parts(tuple, ',', work);
        if members.len() != count {
            return None;
        }
        parts.push(slice_range(value, written, members.get(index)?)?);
    }
    Some(parts)
}

/// The call written at exactly `range`.
pub(super) fn call_at<'source>(
    file: &File<'source>,
    range: ByteRange,
) -> Option<&'source StaticCall> {
    file.python_calls
        .get(&range.start)?
        .iter()
        .copied()
        .find(|call| call.range == range)
}

/// The call of the expression written at exactly `callee`.
pub(super) fn call_of<'source>(
    file: &File<'source>,
    callee: ByteRange,
) -> Option<&'source StaticCall> {
    file.python_calls
        .get(&callee.start)?
        .iter()
        .copied()
        .find(|call| call.callee_range == callee)
}

/// The one positional argument of a call.
pub(super) fn single_argument(
    file: &File<'_>,
    call: &StaticCall,
    work: &mut Work,
) -> Option<ByteRange> {
    match call_arguments(file, call, work)?.as_slice() {
        [argument] => Some(*argument),
        _ => None,
    }
}

/// Whether `argument` is the `strict=...` of a `zip` call, which gives no part.
fn is_strict_option(file: &File<'_>, argument: ByteRange) -> bool {
    let option = file.text(argument).and_then(|text| text.split_once('='));
    option.is_some_and(|(name, value)| {
        PythonKeyword::Strict.matches(name.trim()) && !value.starts_with('=')
    })
}

/// The arguments of a call, as they are written.
pub(super) fn call_arguments(
    file: &File<'_>,
    call: &StaticCall,
    work: &mut Work,
) -> Option<Vec<ByteRange>> {
    let arguments = ByteRange {
        start: call.callee_range.end,
        end: call.range.end,
    };
    let written = file.text(arguments)?;
    let inner = written.trim().strip_prefix('(')?.strip_suffix(')')?;
    top_level_parts(inner, ',', work)
        .into_iter()
        .map(|argument| slice_range(arguments, written, argument))
        .collect()
}
